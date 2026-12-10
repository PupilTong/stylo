//! The rule cache keys an element whose style attribute declares reset
//! longhands on the first rule node below that style attribute, so elements
//! that differ only in such a style attribute share the reset structs the
//! rest of their rules compute.
//!
//! Every cascade here runs twice, through the cache and without it, and the
//! two styles must be equal; a hit is observed as pointer equality of a reset
//! struct that only the shared rules write. The cases follow the eligibility
//! rule: an entry serves a lookup whose style attribute declares every reset
//! longhand the entry's did; a CSS-wide keyword, an arbitrary substitution
//! function, a prioritary or a logical longhand in the style attribute, or a
//! rule node above it that is not passable, keeps the per-element key; the
//! cached conditions still decide a hit; the style adjuster runs on a hit's
//! own values; one key holds at most eight entries.
//!
//! The servo device never reports forced colors, so only the insertion side
//! of that refusal is reachable here.
#![cfg(feature = "lynx")]

#[path = "support/test_element.rs"]
mod test_element;

use euclid::{Scale, Size2D};
use servo_arc::Arc;
use style::applicable_declarations::CascadePriority;
use style::computed_value_flags::ComputedValueFlags;
use style::context::{CascadeInputs, QuirksMode, TreeCountingCaches};
use style::device::Device;
use style::device::servo::FontMetricsProvider;
use style::font_metrics::FontMetrics;
use style::media_queries::{MediaList, MediaType};
use style::properties::{
    ComputedValues, FirstLineReparenting, Importance, PropertyDeclaration,
    PropertyDeclarationBlock, PropertyId, parse_style_attribute, style_structs,
};
use style::queries::values::PrefersColorScheme;
use style::rule_cache::{RuleCache, RuleCacheConditions};
use style::rule_tree::{
    CascadeLevel, CascadeOrigin, RuleCascadeFlags, ShadowCascadeOrder, StrongRuleNode,
    StyleSourceBorrow,
};
use style::servo::media_features::PointerCapabilities;
use style::shared_lock::{Locked, SharedRwLock, StylesheetGuards};
use style::stylesheets::layer_rule::LayerOrder;
use style::stylesheets::{
    AllowImportRules, CssRule, CssRuleType, Origin, Stylesheet, StylesheetInDocument, UrlExtraData,
};
use style::stylist::Stylist;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::{Appearance, CSSPixelLength};
use style::values::specified::font::QueryFontMetricsFlags;
use style_traits::{CSSPixel, DevicePixel};
use test_element::TestElement;

type Block = Arc<Locked<PropertyDeclarationBlock>>;

fn url_data() -> UrlExtraData {
    UrlExtraData::from(::url::Url::parse("https://example.com/").unwrap())
}

#[derive(Debug)]
struct TestFontMetricsProvider;

impl FontMetricsProvider for TestFontMetricsProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        _font: &style_structs::Font,
        _base_size: CSSPixelLength,
        _flags: QueryFontMetricsFlags,
    ) -> FontMetrics {
        FontMetrics::default()
    }

    fn base_size_for_generic(&self, _: GenericFontFamily) -> style::values::computed::Length {
        style::values::computed::Length::new(16.0)
    }
}

fn device() -> Device {
    Device::new(
        ComputedValues::initial_values_with_font_override(style_structs::Font::initial_values()),
        Box::new(TestFontMetricsProvider),
        "Submit".into(),
        (0, 0),
        style::device::servo::MediaData {
            media_type: MediaType::screen(),
            viewport_size: Size2D::<f32, CSSPixel>::new(750.0, 600.0),
            device_size: Size2D::<f32, DevicePixel>::new(750.0, 600.0),
            device_pixel_ratio: Scale::<f32, CSSPixel, DevicePixel>::new(1.0),
            quirks_mode: QuirksMode::NoQuirks,
            prefers_color_scheme: PrefersColorScheme::Light,
            prefers_contrast: style::queries::values::PrefersContrast::NoPreference,
            prefers_reduced_motion: style::queries::values::PrefersReducedMotion::NoPreference,
            prefers_reduced_transparency:
                style::queries::values::PrefersReducedTransparency::NoPreference,
            primary_pointer_capabilities: PointerCapabilities::default(),
            all_pointer_capabilities: PointerCapabilities::default(),
        },
    )
}

#[derive(Clone, Copy)]
enum Source<'a> {
    Ua(&'a Block),
    PresHints(&'a Block),
    Author(&'a Block),
    StyleAttribute(&'a Block),
    Part(&'a Block),
    Animation(&'a Block),
}

impl<'a> Source<'a> {
    fn priority(self) -> (&'a Block, CascadePriority) {
        let (block, level, layer) = match self {
            Self::Ua(block) => (
                block,
                CascadeLevel::new(CascadeOrigin::UA),
                LayerOrder::root(),
            ),
            Self::PresHints(block) => (
                block,
                CascadeLevel::new(CascadeOrigin::PresHints),
                LayerOrder::root(),
            ),
            Self::Author(block) => (
                block,
                CascadeLevel::same_tree_author_normal(),
                LayerOrder::root(),
            ),
            Self::StyleAttribute(block) => (
                block,
                CascadeLevel::same_tree_author_normal(),
                LayerOrder::style_attribute(),
            ),
            Self::Part(block) => (
                block,
                CascadeLevel::author_normal(ShadowCascadeOrder::for_innermost_containing_tree()),
                LayerOrder::root(),
            ),
            Self::Animation(block) => (
                block,
                CascadeLevel::new(CascadeOrigin::Animations),
                LayerOrder::root(),
            ),
        };
        (
            block,
            CascadePriority::new(level, layer, RuleCascadeFlags::empty()),
        )
    }
}

struct Styled {
    style: Arc<ComputedValues>,
    uncached: Arc<ComputedValues>,
    inserted: bool,
}

impl Styled {
    fn copied_flags(&self) -> ComputedValueFlags {
        self.style.flags - self.uncached.flags
    }
}

struct Fixture {
    lock: SharedRwLock,
    stylist: Stylist,
}

impl Fixture {
    fn new() -> Self {
        Self {
            lock: SharedRwLock::new(),
            stylist: Stylist::new(device(), QuirksMode::NoQuirks),
        }
    }

    fn block(&self, origin: Origin, declarations: &str) -> Block {
        let sheet = Stylesheet::from_str(
            &format!("div {{ {declarations} }}"),
            url_data(),
            origin,
            Arc::new(self.lock.wrap(MediaList::empty())),
            self.lock.clone(),
            None,
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::Yes,
        );
        let guard = self.lock.read();
        let rules = sheet.contents(&guard).rules(&guard);
        assert_eq!(rules.len(), 1, "{declarations}");
        match rules[0] {
            CssRule::Style(ref rule) => rule.read_with(&guard).block.clone(),
            ref other => panic!("expected a style rule for `{declarations}`, got {other:?}"),
        }
    }

    fn inline(&self, declarations: &str) -> Block {
        Arc::new(self.lock.wrap(parse_style_attribute(
            declarations,
            &url_data(),
            None,
            QuirksMode::NoQuirks,
            CssRuleType::Style,
        )))
    }

    fn rules(&self, sources: &[Source]) -> StrongRuleNode {
        let guard = self.lock.read();
        let guards = StylesheetGuards::same(&guard);
        self.stylist
            .rule_tree()
            .insert_ordered_rules_with_important(
                sources.iter().map(|source| {
                    let (block, priority) = source.priority();
                    (
                        StyleSourceBorrow::from_declarations(block.borrow_arc()),
                        priority,
                    )
                }),
                &guards,
            )
    }

    fn cascade(
        &self,
        rules: &StrongRuleNode,
        parent: Option<&ComputedValues>,
        cache: Option<&RuleCache>,
        conditions: &mut RuleCacheConditions,
    ) -> Arc<ComputedValues> {
        let guard = self.lock.read();
        let guards = StylesheetGuards::same(&guard);
        self.stylist.cascade_style_and_visited(
            Some(TestElement::div()),
            None,
            &inputs(rules),
            &guards,
            parent,
            parent,
            FirstLineReparenting::No,
            &Default::default(),
            cache,
            conditions,
            &mut TreeCountingCaches::default(),
        )
    }

    fn parent(&self, declarations: &str) -> Arc<ComputedValues> {
        let block = self.block(Origin::Author, declarations);
        let rules = self.rules(&[Source::Author(&block)]);
        self.cascade(&rules, None, None, &mut RuleCacheConditions::default())
    }

    fn style_with(
        &self,
        cache: &mut RuleCache,
        sources: &[Source],
        parent: Option<&ComputedValues>,
        allow_style_attribute: bool,
    ) -> Styled {
        let rules = self.rules(sources);
        let mut conditions = RuleCacheConditions::default();
        let style = self.cascade(&rules, parent, Some(cache), &mut conditions);
        let uncached = self.cascade(&rules, parent, None, &mut RuleCacheConditions::default());
        assert_same_values(&style, &uncached);
        assert!(
            style.flags.contains(uncached.flags),
            "cached {:?}, uncached {:?}",
            style.flags,
            uncached.flags
        );
        let guard = self.lock.read();
        let guards = StylesheetGuards::same(&guard);
        let inserted = cache.insert_if_possible(
            &guards,
            &style,
            None,
            &inputs(&rules),
            &conditions,
            allow_style_attribute,
        );
        Styled {
            style,
            uncached,
            inserted,
        }
    }

    fn style(
        &self,
        cache: &mut RuleCache,
        sources: &[Source],
        parent: Option<&ComputedValues>,
    ) -> Styled {
        let styled = self.style_with(cache, sources, parent, true);
        assert_eq!(styled.copied_flags(), ComputedValueFlags::empty());
        styled
    }
}

fn inputs(rules: &StrongRuleNode) -> CascadeInputs {
    CascadeInputs {
        rules: Some(rules.clone()),
        visited_rules: None,
        flags: Default::default(),
        included_cascade_flags: RuleCascadeFlags::empty(),
    }
}

fn assert_same_values(cached: &ComputedValues, uncached: &ComputedValues) {
    macro_rules! same_structs {
        ($($getter:ident),+) => {
            $(assert!(
                cached.$getter() == uncached.$getter(),
                "{}: cached {:#?}, uncached {:#?}",
                stringify!($getter),
                cached.$getter(),
                uncached.$getter(),
            );)+
        };
    }
    same_structs!(
        get_background,
        get_border,
        get_box,
        get_column,
        get_counters,
        get_effects,
        get_font,
        get_inherited_box,
        get_inherited_svg,
        get_inherited_text,
        get_inherited_ui,
        get_margin,
        get_outline,
        get_padding,
        get_position,
        get_svg,
        get_text,
        get_ui
    );
    assert!(cached.custom_properties() == uncached.custom_properties());
    assert_eq!(cached.writing_mode, uncached.writing_mode);
    assert!(cached.effective_zoom == uncached.effective_zoom);
    assert!(cached.rules == uncached.rules);
    assert_eq!(
        cached.visited_style().is_some(),
        uncached.visited_style().is_some()
    );
}

fn shares_rule_structs(a: &Styled, b: &Styled) -> bool {
    std::ptr::eq(a.style.get_padding(), b.style.get_padding())
}

fn value_of(style: &ComputedValues, property: &str) -> String {
    let id = PropertyId::parse_enabled_for_all_content(property)
        .unwrap_or_else(|_| panic!("{property}"))
        .longhand_id()
        .unwrap_or_else(|| panic!("{property} is a longhand"));
    let mut out = String::new();
    style
        .computed_or_resolved_value(id, None, &mut out)
        .unwrap();
    out
}

fn colorful_view_rules(fx: &Fixture) -> (Block, Block) {
    (
        fx.block(
            Origin::UserAgent,
            "border-width: 0; border-style: solid; position: relative; overflow: clip; \
             min-width: 0",
        ),
        fx.block(
            Origin::Author,
            "width: 15%; height: 20%; margin: 1px; padding: 1px",
        ),
    )
}

#[test]
fn style_attributes_that_differ_in_reset_values_share_the_other_reset_structs() {
    let fx = Fixture::new();
    let (ua, author) = colorful_view_rules(&fx);
    let mut cache = RuleCache::new();
    let colors = ["red", "lime", "blue", "rgb(1, 2, 3)", "transparent"];
    let styled: Vec<Styled> = colors
        .iter()
        .map(|color| {
            let inline = fx.inline(&format!("background-color: {color}"));
            fx.style(
                &mut cache,
                &[
                    Source::Ua(&ua),
                    Source::Author(&author),
                    Source::StyleAttribute(&inline),
                ],
                None,
            )
        })
        .collect();

    let first = &styled[0];
    assert!(first.inserted);
    for other in &styled[1..] {
        assert!(!other.inserted, "a hit is never inserted again");
        assert!(shares_rule_structs(first, other));
        assert!(std::ptr::eq(first.style.get_box(), other.style.get_box()));
        assert!(std::ptr::eq(
            first.style.get_position(),
            other.style.get_position()
        ));
        assert!(!std::ptr::eq(
            first.style.get_background(),
            other.style.get_background()
        ));
    }
    assert_eq!(
        value_of(&styled[0].style, "background-color"),
        "rgb(255, 0, 0)"
    );
    assert_eq!(
        value_of(&styled[2].style, "background-color"),
        "rgb(0, 0, 255)"
    );
    assert_eq!(value_of(&styled[3].style, "width"), "15%");
    assert_eq!(value_of(&styled[4].style, "margin-top"), "1px");
}

#[test]
fn an_entry_serves_a_style_attribute_declaring_at_least_its_reset_longhands() {
    let fx = Fixture::new();
    let author = fx.block(
        Origin::Author,
        "width: 50px; height: 7px; margin: 1px; padding: 1px",
    );
    let mut cache = RuleCache::new();
    let mut with = |inline: Option<&str>| {
        let inline = inline.map(|declarations| fx.inline(declarations));
        let mut sources = vec![Source::Author(&author)];
        sources.extend(inline.as_ref().map(Source::StyleAttribute));
        fx.style(&mut cache, &sources, None)
    };

    let e = with(Some("width: 10px"));
    assert!(e.inserted);

    let h = with(Some("height: 1px"));
    assert!(!shares_rule_structs(&e, &h));
    assert!(h.inserted);
    assert_eq!(value_of(&h.style, "width"), "50px");
    assert_eq!(value_of(&h.style, "height"), "1px");

    let g = with(None);
    assert!(!shares_rule_structs(&e, &g));
    assert!(!shares_rule_structs(&h, &g));
    assert!(g.inserted);
    assert_eq!(value_of(&g.style, "width"), "50px");
    assert_eq!(value_of(&g.style, "height"), "7px");

    let f = with(Some("width: 20px; height: 5px"));
    assert!(shares_rule_structs(&e, &f));
    assert!(!f.inserted);
    assert_eq!(value_of(&f.style, "width"), "20px");
    assert_eq!(value_of(&f.style, "height"), "5px");

    let i = with(Some("margin-left: 3px"));
    assert!(shares_rule_structs(&g, &i));
    assert!(!std::ptr::eq(g.style.get_margin(), i.style.get_margin()));
    assert_eq!(value_of(&i.style, "width"), "50px");
    assert_eq!(value_of(&i.style, "height"), "7px");
    assert_eq!(value_of(&i.style, "margin-left"), "3px");
    assert_eq!(value_of(&i.style, "margin-right"), "1px");
}

#[test]
fn inherited_and_custom_declarations_in_the_style_attribute_do_not_limit_a_hit() {
    let fx = Fixture::new();
    let (ua, author) = colorful_view_rules(&fx);
    let mut cache = RuleCache::new();
    let mut with = |declarations: &str| {
        let inline = fx.inline(declarations);
        fx.style(
            &mut cache,
            &[
                Source::Ua(&ua),
                Source::Author(&author),
                Source::StyleAttribute(&inline),
            ],
            None,
        )
    };

    let color_only = with("color: red");
    assert!(color_only.inserted);
    let mixed = with("--tint: 4; color: blue; background-color: red");
    assert!(shares_rule_structs(&color_only, &mixed));
    assert_eq!(value_of(&mixed.style, "color"), "rgb(0, 0, 255)");
    assert_eq!(value_of(&mixed.style, "background-color"), "rgb(255, 0, 0)");
    assert!(mixed.style.custom_properties() == mixed.uncached.custom_properties());
}

#[test]
fn a_style_attribute_with_an_ineligible_reset_declaration_keeps_the_per_element_key() {
    let fx = Fixture::new();
    let parent = fx.parent("width: 33px; --w: 8px");
    let author = fx.block(
        Origin::Author,
        "width: 50px; margin: 1px; padding: 1px; --x: 1; --w: 7px",
    );
    let cases = [
        ("width: initial", "width", "auto"),
        ("width: unset", "width", "auto"),
        ("width: inherit", "width", "33px"),
        ("width: revert", "width", "auto"),
        ("width: revert-layer", "width", "50px"),
        ("width: var(--missing)", "width", "auto"),
        ("width: var(--w)", "width", "7px"),
        ("width: env(safe-area-inset-left, 4px)", "width", "0px"),
        ("width: attr(data-w px, 3px)", "width", "3px"),
        (
            "width: if(style(--x: 1): 11px; else: 12px)",
            "width",
            "11px",
        ),
        ("margin-inline-start: 3px; width: 6px", "margin-left", "3px"),
    ];
    for (declarations, property, expected) in cases {
        let mut cache = RuleCache::new();
        let plain = fx.inline("width: 10px");
        let e = fx.style(
            &mut cache,
            &[Source::Author(&author), Source::StyleAttribute(&plain)],
            Some(&parent),
        );
        assert!(e.inserted, "{declarations}");

        let inline = fx.inline(declarations);
        assert!(
            !inline.read_with(&fx.lock.read()).declarations().is_empty(),
            "`{declarations}` must parse"
        );
        let f = fx.style(
            &mut cache,
            &[Source::Author(&author), Source::StyleAttribute(&inline)],
            Some(&parent),
        );
        assert!(!shares_rule_structs(&e, &f), "{declarations}");
        assert_eq!(value_of(&f.style, property), expected, "{declarations}");
    }
}

#[test]
fn a_prioritary_reset_longhand_in_the_style_attribute_keeps_the_per_element_key() {
    let fx = Fixture::new();
    let author = fx.block(Origin::Author, "width: 50px; margin: 1px; padding: 1px");
    let mut cache = RuleCache::new();
    let plain = fx.inline("width: 10px");
    let e = fx.style(
        &mut cache,
        &[Source::Author(&author), Source::StyleAttribute(&plain)],
        None,
    );
    assert!(e.inserted);

    let mut block = parse_style_attribute(
        "width: 3px",
        &url_data(),
        None,
        QuirksMode::NoQuirks,
        CssRuleType::Style,
    );
    block.push(
        PropertyDeclaration::Appearance(Appearance::Auto),
        Importance::Normal,
    );
    let appearance = Arc::new(fx.lock.wrap(block));
    let f = fx.style(
        &mut cache,
        &[Source::Author(&author), Source::StyleAttribute(&appearance)],
        None,
    );
    assert!(!shares_rule_structs(&e, &f));
    assert_eq!(f.style.get_box().slow_clone_appearance(), Appearance::Auto);
    assert_eq!(value_of(&f.style, "width"), "3px");
}

#[test]
fn important_declarations_in_the_style_attribute_are_reapplied() {
    let fx = Fixture::new();
    let author = fx.block(Origin::Author, "width: 50px; margin: 1px; padding: 1px");
    let mut cache = RuleCache::new();
    let mut with = |declarations: &str| {
        let inline = fx.inline(declarations);
        fx.style(
            &mut cache,
            &[Source::Author(&author), Source::StyleAttribute(&inline)],
            None,
        )
    };

    let e = with("width: 10px !important");
    assert!(e.inserted);
    let f = with("width: 20px !important");
    assert!(shares_rule_structs(&e, &f));
    assert_eq!(value_of(&f.style, "width"), "20px");
    let g = with("width: 30px; height: 4px !important");
    assert!(shares_rule_structs(&e, &g));
    assert_eq!(value_of(&g.style, "width"), "30px");
    assert_eq!(value_of(&g.style, "height"), "4px");
}

#[test]
fn an_important_author_rule_keeps_the_per_element_key() {
    let fx = Fixture::new();
    for (author, expected) in [
        ("width: 5px !important; padding: 1px", ["5px", "5px"]),
        ("color: red !important; padding: 1px", ["9px", "8px"]),
    ] {
        let author = fx.block(Origin::Author, author);
        let mut cache = RuleCache::new();
        let mut with = |declarations: &str| {
            let inline = fx.inline(declarations);
            fx.style(
                &mut cache,
                &[Source::Author(&author), Source::StyleAttribute(&inline)],
                None,
            )
        };
        let e = with("width: 9px");
        let f = with("width: 8px");
        assert!(!shares_rule_structs(&e, &f));
        assert_eq!(value_of(&e.style, "width"), expected[0]);
        assert_eq!(value_of(&f.style, "width"), expected[1]);
    }
}

#[test]
fn cached_conditions_still_decide_a_hit() {
    let fx = Fixture::new();
    let author = fx.block(Origin::Author, "width: 10em; padding: 1px");
    let mut cache = RuleCache::new();
    let mut with = |declarations: &str| {
        let inline = fx.inline(declarations);
        fx.style(
            &mut cache,
            &[Source::Author(&author), Source::StyleAttribute(&inline)],
            None,
        )
    };

    let e = with("font-size: 20px; background-color: red");
    assert!(e.inserted);
    assert_eq!(value_of(&e.style, "width"), "200px");
    let f = with("font-size: 30px; background-color: blue");
    assert!(!shares_rule_structs(&e, &f));
    assert!(f.inserted);
    assert_eq!(value_of(&f.style, "width"), "300px");
    let g = with("font-size: 20px; background-color: lime");
    assert!(shares_rule_structs(&e, &g));
    assert_eq!(value_of(&g.style, "width"), "200px");
    let h = with("font-size: 30px; background-color: lime; width: 3em");
    assert!(shares_rule_structs(&f, &h));
    assert_eq!(value_of(&h.style, "width"), "90px");
}

#[test]
fn the_style_adjuster_runs_on_the_values_of_a_hit() {
    let fx = Fixture::new();
    let ua = fx.block(Origin::UserAgent, "display: inline; padding: 1px");
    let relative = fx.parent("display: relative");
    let flex = fx.parent("display: flex");
    let with = |cache: &mut RuleCache, declarations: &str, parent: &ComputedValues| {
        let inline = fx.inline(declarations);
        fx.style(
            cache,
            &[Source::Ua(&ua), Source::StyleAttribute(&inline)],
            Some(parent),
        )
    };

    let mut cache = RuleCache::new();
    let e = with(&mut cache, "left: 1px", &relative);
    assert!(e.inserted);
    assert_eq!(value_of(&e.style, "display"), "inline");

    let absolute = with(&mut cache, "left: 2px; position: absolute", &relative);
    assert!(shares_rule_structs(&e, &absolute));
    assert_eq!(value_of(&absolute.style, "display"), "block");
    assert_eq!(value_of(&absolute.style, "position"), "absolute");

    let paired = with(&mut cache, "left: 3px; overflow-x: scroll", &relative);
    assert!(shares_rule_structs(&e, &paired));
    assert_eq!(value_of(&paired.style, "overflow-x"), "scroll");
    assert_eq!(value_of(&paired.style, "overflow-y"), "hidden");

    let flex_item = with(&mut cache, "left: 4px", &flex);
    assert!(shares_rule_structs(&e, &flex_item));
    assert_eq!(value_of(&flex_item.style, "display"), "block");

    let mut fresh = RuleCache::new();
    let blockified = with(&mut fresh, "left: 5px", &flex);
    assert!(
        !blockified.inserted,
        "a style the adjuster changed is never cached"
    );
    assert_eq!(value_of(&blockified.style, "display"), "block");
}

#[test]
fn animation_nodes_above_the_style_attribute() {
    let fx = Fixture::new();
    let (ua, author) = colorful_view_rules(&fx);
    for (animated, shared) in [("color: red", true), ("transform: rotate(1deg)", false)] {
        let animation = fx.block(Origin::Author, animated);
        let mut cache = RuleCache::new();
        let mut with = |declarations: &str| {
            let inline = fx.inline(declarations);
            fx.style(
                &mut cache,
                &[
                    Source::Ua(&ua),
                    Source::Author(&author),
                    Source::StyleAttribute(&inline),
                    Source::Animation(&animation),
                ],
                None,
            )
        };
        let e = with("background-color: red");
        let f = with("background-color: blue");
        assert_eq!(shares_rule_structs(&e, &f), shared, "{animated}");
    }
}

#[test]
fn an_outer_tree_part_rule_above_the_style_attribute_keeps_the_per_element_key() {
    let fx = Fixture::new();
    let (ua, author) = colorful_view_rules(&fx);
    let part = fx.block(Origin::Author, "opacity: 0.5");
    let mut cache = RuleCache::new();
    let mut with = |declarations: &str| {
        let inline = fx.inline(declarations);
        fx.style(
            &mut cache,
            &[
                Source::Ua(&ua),
                Source::Author(&author),
                Source::StyleAttribute(&inline),
                Source::Part(&part),
            ],
            None,
        )
    };
    let e = with("background-color: red");
    let f = with("background-color: blue");
    assert!(!shares_rule_structs(&e, &f));
    assert_eq!(value_of(&f.style, "opacity"), "0.5");
}

#[test]
fn a_shared_presentational_hint_below_the_style_attribute_is_the_key() {
    let fx = Fixture::new();
    let hints = fx.block(Origin::Author, "width: 3px; padding: 1px");
    let mut cache = RuleCache::new();
    let mut with = |declarations: &str| {
        let inline = fx.inline(declarations);
        fx.style(
            &mut cache,
            &[Source::PresHints(&hints), Source::StyleAttribute(&inline)],
            None,
        )
    };
    let e = with("height: 1px");
    let f = with("height: 2px; background-color: red");
    assert!(shares_rule_structs(&e, &f));
    assert_eq!(value_of(&f.style, "width"), "3px");
    assert_eq!(value_of(&f.style, "height"), "2px");
}

#[test]
fn an_entry_filed_without_style_attribute_keying_is_not_found_with_it() {
    let fx = Fixture::new();
    let (ua, author) = colorful_view_rules(&fx);
    let mut cache = RuleCache::new();
    let red = fx.inline("background-color: red");
    let blue = fx.inline("background-color: blue");
    let lime = fx.inline("background-color: lime");
    let sources = |inline| {
        [
            Source::Ua(&ua),
            Source::Author(&author),
            Source::StyleAttribute(inline),
        ]
    };

    let e = fx.style_with(&mut cache, &sources(&red), None, false);
    assert!(e.inserted);
    let f = fx.style(&mut cache, &sources(&blue), None);
    assert!(!shares_rule_structs(&e, &f));
    assert!(f.inserted);
    let g = fx.style(&mut cache, &sources(&lime), None);
    assert!(shares_rule_structs(&f, &g));
}

#[test]
fn a_hit_copies_the_entrys_dependency_flags() {
    let fx = Fixture::new();
    let author = fx.block(Origin::Author, "height: 5px; padding: 1px");
    let mut cache = RuleCache::new();
    let rpx = fx.inline("width: 10rpx");
    let px = fx.inline("width: 10px");

    let e = fx.style(
        &mut cache,
        &[Source::Author(&author), Source::StyleAttribute(&rpx)],
        None,
    );
    assert!(e.inserted);
    assert!(
        e.style
            .flags
            .contains(ComputedValueFlags::USES_VIEWPORT_UNITS)
    );
    assert_eq!(value_of(&e.style, "width"), "10px");

    let f = fx.style_with(
        &mut cache,
        &[Source::Author(&author), Source::StyleAttribute(&px)],
        None,
        true,
    );
    assert!(shares_rule_structs(&e, &f));
    assert_eq!(f.copied_flags(), ComputedValueFlags::USES_VIEWPORT_UNITS);
}

#[test]
fn one_key_holds_at_most_eight_entries() {
    let fx = Fixture::new();
    let author = fx.block(Origin::Author, "padding: 1em");
    let mut cache = RuleCache::new();
    let mut with = |size: u32, color: &str| {
        let inline = fx.inline(&format!("font-size: {size}px; background-color: {color}"));
        let styled = fx.style(
            &mut cache,
            &[Source::Author(&author), Source::StyleAttribute(&inline)],
            None,
        );
        assert_eq!(value_of(&styled.style, "padding-top"), format!("{size}px"));
        styled
    };

    let first: Vec<Styled> = (1..=20).map(|size| with(size, "red")).collect();
    for (styled, size) in first.iter().zip(1..) {
        assert_eq!(styled.inserted, size <= 8, "font-size {size}px");
    }
    for (styled, size) in first.iter().zip(1..) {
        let again = with(size, "blue");
        assert_eq!(
            shares_rule_structs(styled, &again),
            size <= 8,
            "font-size {size}px"
        );
        assert!(!again.inserted);
    }

    let mut fresh = RuleCache::new();
    let inline = fx.inline("font-size: 9px; background-color: red");
    let ninth = fx.style(
        &mut fresh,
        &[Source::Author(&author), Source::StyleAttribute(&inline)],
        None,
    );
    assert!(ninth.inserted, "the ninth size is cacheable on its own");
}
