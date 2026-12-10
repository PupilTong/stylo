/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A cache from rule node to computed values, in order to cache reset
//! properties.
//!
//! A cascade that hits copies the entry's reset structs and cascades only the inherited
//! longhands. The key is the first rule node, walking from the leaf, whose declarations can make
//! the reset structs differ: animation, presentational-hint and style-attribute nodes that declare
//! no reset longhand are passed.
//!
//! A style attribute that declares reset longhands is a per-element node, so keying on it never
//! hits. When each of its reset declarations is a plain value (no CSS-wide keyword, no arbitrary
//! substitution function, no prioritary or logical longhand), the key is the first node below it
//! and the entry records the reset longhands that style attribute declares. A lookup may use an
//! entry only when its own style attribute declares all of them, and the hit cascades those
//! longhands again from the lookup's own declarations. No node above the style attribute may
//! declare a reset longhand, so the style attribute wins each longhand it declares, and both
//! elements cascade every other reset longhand from the same rule path. That relies on no
//! non-prioritary longhand reading another's computed value, which the cascade already assumes
//! when it applies them in declaration order.
//!
//! Forced colors rewrite author colors during the cascade, so they turn this keying off. A key
//! holds at most `MAX_ENTRIES_PER_KEY` entries, which bounds the scan of a key that many elements
//! share with differing conditions or style attributes.
//!
//! In debug builds, `STYLO_VERIFY_RULE_CACHE=1` makes every cascade that consults the cache run a
//! second time without it, and panics when the two styles differ in anything but the dependency
//! flags a hit copies.

use crate::FxHashMap;
use crate::computed_value_flags::ComputedValueFlags;
use crate::context::CascadeInputs;
use crate::logical_geometry::WritingMode;
use crate::properties::{
    ComputedValues, LonghandIdSet, PrioritaryPropertyId, PropertyDeclarationBlock,
    PropertyDeclarationId, StyleBuilder,
};
use crate::rule_tree::{CascadeOrigin, RuleCascadeFlags, StrongRuleNode};
use crate::selector_parser::PseudoElement;
use crate::shared_lock::{Locked, StylesheetGuards};
use crate::values::computed::{Context, NonNegativeLength};
use crate::values::specified::color::ColorSchemeFlags;
use servo_arc::Arc;
use smallvec::SmallVec;

const MAX_ENTRIES_PER_KEY: usize = 8;

/// The conditions for caching and matching a style in the rule cache.
#[derive(Clone, Debug, Default)]
pub struct RuleCacheConditions {
    uncacheable: bool,
    font_size: Option<NonNegativeLength>,
    line_height: Option<NonNegativeLength>,
    writing_mode: Option<WritingMode>,
    color_scheme: Option<ColorSchemeFlags>,
}

impl RuleCacheConditions {
    /// Sets the style as depending in the font-size value.
    pub fn set_font_size_dependency(&mut self, font_size: NonNegativeLength) {
        debug_assert!(self.font_size.is_none_or(|f| f == font_size));
        self.font_size = Some(font_size);
    }

    /// Sets the style as depending in the line-height value.
    pub fn set_line_height_dependency(&mut self, line_height: NonNegativeLength) {
        debug_assert!(self.line_height.is_none_or(|l| l == line_height));
        self.line_height = Some(line_height);
    }

    /// Sets the style as depending in the color-scheme property value.
    pub fn set_color_scheme_dependency(&mut self, color_scheme: ColorSchemeFlags) {
        debug_assert!(self.color_scheme.is_none_or(|cs| cs == color_scheme));
        self.color_scheme = Some(color_scheme);
    }

    /// Sets the style as uncacheable.
    pub fn set_uncacheable(&mut self) {
        self.uncacheable = true;
    }

    /// Sets the style as depending in the writing-mode value `writing_mode`.
    pub fn set_writing_mode_dependency(&mut self, writing_mode: WritingMode) {
        debug_assert!(self.writing_mode.is_none_or(|wm| wm == writing_mode));
        self.writing_mode = Some(writing_mode);
    }

    /// Returns whether the current style's reset properties are cacheable.
    fn cacheable(&self) -> bool {
        !self.uncacheable
    }
}

#[derive(Debug)]
struct CachedConditions {
    font_size: Option<NonNegativeLength>,
    line_height: Option<NonNegativeLength>,
    color_scheme: Option<ColorSchemeFlags>,
    writing_mode: Option<WritingMode>,
    style_attribute: LonghandIdSet,
}

impl CachedConditions {
    /// Returns whether `style` matches the conditions.
    fn matches(&self, cached_style: &ComputedValues, style: &StyleBuilder) -> bool {
        if cached_style.effective_zoom != style.effective_zoom {
            return false;
        }

        if cached_style
            .flags
            .intersects(ComputedValueFlags::IS_IN_APPEARANCE_BASE_SUBTREE)
            != style
                .flags()
                .intersects(ComputedValueFlags::IS_IN_APPEARANCE_BASE_SUBTREE)
        {
            return false;
        }

        if let Some(fs) = self.font_size
            && style.get_font().slow_clone_font_size().computed_size != fs
        {
            return false;
        }

        if let Some(lh) = self.line_height {
            let new_line_height =
                style
                    .device
                    .calc_line_height(style.get_font(), style.writing_mode, None);
            if new_line_height != lh {
                return false;
            }
        }

        if self
            .color_scheme
            .is_some_and(|cs| style.get_inherited_ui().color_scheme_bits() != cs)
        {
            return false;
        }

        if self.writing_mode.is_some_and(|wm| style.writing_mode != wm) {
            return false;
        }

        true
    }
}

/// A rule cache entry whose reset structs a cascade can take.
pub struct CacheHit<'a> {
    /// The style whose reset structs the cascade copies.
    pub style: &'a ComputedValues,
    /// The reset longhands the cascade applies again from its own style attribute.
    pub reapply: LonghandIdSet,
}

struct CacheKey<'r> {
    node: &'r StrongRuleNode,
    style_attribute: LonghandIdSet,
}

impl<'r> CacheKey<'r> {
    fn at(node: &'r StrongRuleNode) -> Self {
        Self {
            node,
            style_attribute: LonghandIdSet::new(),
        }
    }
}

enum Step<'a> {
    Pass,
    Stop,
    StyleAttribute(
        &'a Arc<Locked<PropertyDeclarationBlock>>,
        &'a PropertyDeclarationBlock,
    ),
}

fn step<'a>(guards: &'a StylesheetGuards<'a>, node: &'a StrongRuleNode) -> Step<'a> {
    let priority = node.cascade_priority();
    let level = priority.cascade_level();
    let in_style_attribute = priority.layer_order().is_style_attribute_layer();
    if !(level.is_animation() || level.origin() == CascadeOrigin::PresHints || in_style_attribute) {
        return Step::Stop;
    }
    let Some(source) = node.style_source() else {
        return Step::Pass;
    };
    let block = source.get();
    let decls = block.read_with(level.guard(guards));
    if !decls.contains_any_reset() {
        Step::Pass
    } else if in_style_attribute {
        Step::StyleAttribute(block, decls)
    } else {
        Step::Stop
    }
}

fn style_attribute_reset_longhands(decls: &PropertyDeclarationBlock) -> Option<LonghandIdSet> {
    let mut longhands = LonghandIdSet::new();
    for decl in decls.declarations() {
        let PropertyDeclarationId::Longhand(id) = decl.id() else {
            continue;
        };
        if id.inherited() {
            continue;
        }
        if id.is_logical()
            || PrioritaryPropertyId::from_longhand(id).is_some()
            || decl.get_css_wide_keyword().is_some()
            || decl.is_unparsed()
        {
            return None;
        }
        longhands.insert(id);
    }
    Some(longhands)
}

fn is_node_of(node: &StrongRuleNode, block: &Arc<Locked<PropertyDeclarationBlock>>) -> bool {
    node.cascade_priority()
        .layer_order()
        .is_style_attribute_layer()
        && node
            .style_source()
            .is_some_and(|source| Arc::ptr_eq(source.get(), block))
}

fn key<'r>(
    guards: &StylesheetGuards,
    mut rule_node: Option<&'r StrongRuleNode>,
    allow_style_attribute: bool,
) -> Option<CacheKey<'r>> {
    while let Some(node) = rule_node {
        let (block, decls) = match step(guards, node) {
            Step::Pass => {
                rule_node = node.parent();
                continue;
            },
            Step::Stop => return Some(CacheKey::at(node)),
            Step::StyleAttribute(block, decls) => (block, decls),
        };
        let Some(longhands) = allow_style_attribute
            .then(|| style_attribute_reset_longhands(decls))
            .flatten()
        else {
            return Some(CacheKey::at(node));
        };
        let mut passed_normal = !node.cascade_level().is_important();
        let mut below = node.parent();
        while let Some(candidate) = below {
            if is_node_of(candidate, block) {
                passed_normal |= !candidate.cascade_level().is_important();
            } else {
                match step(guards, candidate) {
                    Step::Pass => {},
                    Step::Stop if passed_normal => {
                        return Some(CacheKey {
                            node: candidate,
                            style_attribute: longhands,
                        });
                    },
                    Step::Stop | Step::StyleAttribute(..) => return Some(CacheKey::at(node)),
                }
            }
            below = candidate.parent();
        }
        return Some(CacheKey::at(node));
    }
    None
}

/// A TLS cache from rules matched to computed values.
pub struct RuleCache {
    // FIXME(emilio): Consider using LRUCache or something like that?
    map: FxHashMap<StrongRuleNode, SmallVec<[(CachedConditions, Arc<ComputedValues>); 1]>>,
}

impl Default for RuleCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RuleCache {
    /// Creates an empty `RuleCache`.
    pub fn new() -> Self {
        Self {
            map: FxHashMap::default(),
        }
    }

    /// Finds a node in the properties matched cache.
    ///
    /// This needs to receive a `StyleBuilder` with the `early` properties
    /// already applied.
    pub fn find(&self, guards: &StylesheetGuards, context: &Context) -> Option<CacheHit<'_>> {
        // A pseudo-element with property restrictions can result in different
        // computed values if it's also used for a non-pseudo.
        if context
            .builder
            .pseudo
            .is_some_and(|p| !p.property_restriction().is_empty())
        {
            return None;
        }

        if context
            .included_cascade_flags
            .contains(RuleCascadeFlags::STARTING_STYLE)
        {
            // We don't want to cache nor include starting-style rules.
            return None;
        }

        let allow_style_attribute = !context.builder.device.forced_colors().is_active();
        let key = key(
            guards,
            context.builder.rules.as_ref(),
            allow_style_attribute,
        )?;
        let cached_values = self.map.get(key.node)?;

        for (conditions, values) in cached_values.iter() {
            if key
                .style_attribute
                .contains_all(&conditions.style_attribute)
                && conditions.matches(values, &context.builder)
            {
                debug!("Using cached reset style with conditions {:?}", conditions);
                return Some(CacheHit {
                    style: values,
                    reapply: key.style_attribute,
                });
            }
        }
        None
    }

    /// Inserts a node into the rules cache if possible.
    ///
    /// Returns whether the style was inserted into the cache.
    pub fn insert_if_possible(
        &mut self,
        guards: &StylesheetGuards,
        style: &Arc<ComputedValues>,
        pseudo: Option<&PseudoElement>,
        inputs: &CascadeInputs,
        conditions: &RuleCacheConditions,
        allow_style_attribute: bool,
    ) -> bool {
        if !conditions.cacheable() {
            return false;
        }

        // A pseudo-element with property restrictions can result in different computed values if
        // it's also used for a non-pseudo.
        // TODO: we could consider inserting them and just checking the builder like we do for zoom.
        if pseudo.is_some_and(|p| !p.property_restriction().is_empty()) {
            return false;
        }

        // Don't insert @starting-style styles in the cache, for the same reason.
        if inputs
            .included_cascade_flags
            .contains(RuleCascadeFlags::STARTING_STYLE)
        {
            return false;
        }

        let Some(key) = key(guards, style.rules.as_ref(), allow_style_attribute) else {
            return false;
        };
        let entries = self.map.entry(key.node.clone()).or_default();
        if entries.len() >= MAX_ENTRIES_PER_KEY {
            return false;
        }

        debug!(
            "Inserting cached reset style with conditions {:?}",
            conditions
        );
        let cached_conditions = CachedConditions {
            writing_mode: conditions.writing_mode,
            font_size: conditions.font_size,
            line_height: conditions.line_height,
            color_scheme: conditions.color_scheme,
            style_attribute: key.style_attribute,
        };
        entries.push((cached_conditions, style.clone()));
        true
    }
}

#[cfg(all(debug_assertions, feature = "servo"))]
pub(crate) fn verification_enabled() -> bool {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var_os("STYLO_VERIFY_RULE_CACHE")
            .is_some_and(|value| !value.is_empty() && value != "0")
    });
    *ENABLED
}

#[cfg(all(debug_assertions, feature = "servo"))]
pub(crate) fn verify_against_uncached(
    element: &dyn std::fmt::Debug,
    cached: &ComputedValues,
    uncached: &ComputedValues,
) {
    let mut differences = Vec::new();
    for (style_struct, longhands) in crate::properties::differing_style_structs(cached, uncached) {
        if longhands.is_empty() {
            differences.push(format!("{style_struct}: a field that is no longhand"));
        }
        for id in longhands.iter() {
            let property = PropertyDeclarationId::Longhand(id);
            differences.push(format!(
                "{}: cached `{}`, uncached `{}`",
                id.name(),
                cached.computed_value_to_string(property),
                uncached.computed_value_to_string(property),
            ));
        }
    }
    if cached.custom_properties() != uncached.custom_properties() {
        differences.push("custom properties".to_owned());
    }
    if cached.attribute_references != uncached.attribute_references {
        differences.push("attribute references".to_owned());
    }
    if cached.writing_mode != uncached.writing_mode {
        differences.push(format!(
            "writing mode: cached {:?}, uncached {:?}",
            cached.writing_mode, uncached.writing_mode
        ));
    }
    if cached.effective_zoom != uncached.effective_zoom {
        differences.push(format!(
            "effective zoom: cached {:?}, uncached {:?}",
            cached.effective_zoom, uncached.effective_zoom
        ));
    }
    if cached.rules != uncached.rules {
        differences.push("rules".to_owned());
    }
    if cached.visited_style().is_some() != uncached.visited_style().is_some() {
        differences.push("visited style presence".to_owned());
    }
    let exact = ComputedValueFlags::HAS_AUTHOR_OR_USER_SPECIFIED_BORDER_BACKGROUND
        | ComputedValueFlags::HAS_AUTHOR_OR_USER_SPECIFIED_GRID_AUTO_FLOW
        | ComputedValueFlags::IS_IN_APPEARANCE_BASE_SUBTREE;
    let over_approximated = ComputedValueFlags::rule_cache_copied_flags() - exact;
    if !cached.flags.contains(uncached.flags)
        || !over_approximated.contains(cached.flags - uncached.flags)
    {
        differences.push(format!(
            "flags: cached {:?}, uncached {:?}",
            cached.flags, uncached.flags
        ));
    }
    if !differences.is_empty() {
        panic!(
            "rule cache verification failed for {element:?}:\n  {}",
            differences.join("\n  ")
        );
    }
}
