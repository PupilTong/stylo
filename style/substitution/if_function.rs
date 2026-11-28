/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `if()` arbitrary substitution function, under the `lynx` feature.
//! https://drafts.csswg.org/css-values-5/#if-notation
//!
//! The branches are kept unparsed until substitution: a condition is parsed as an
//! `<if-condition>` (`crate::queries::if_condition`) only after the substitution functions in it
//! were substituted, and a value is substituted only when its condition is the first true one.

use super::{
    ArbitraryDeclarationValue, ReferenceFlags, References, Substitution, SubstitutionParserContext,
    SubstitutionReplacementContext, ValueEnd, VarFunction, parse_declaration_value_block_until,
};
use crate::computed_value_flags::ComputedValueFlags;
use crate::custom_properties::{ComputedSubstitutionFunctions, Name, VariableValue};
use crate::derives::*;
use crate::properties_and_values::{
    rule::Descriptors as PropertyDescriptors, value::ComputedValue as ComputedRegisteredValue,
};
use crate::queries::{condition::StyleQuerySubject, if_condition::IfCondition};
use crate::values::computed;
use cssparser::{Delimiter, Parser, SourcePosition, Token, TokenSerializationType};
use smallvec::SmallVec;
use std::cell::Cell;
use std::num;
use style_traits::{ParseError, StyleParseErrorKind};
use thin_vec::ThinVec;

/// One `<if-args-branch>` of an `if()`: `<declaration-value> : <declaration-value>?`.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct IfBranch {
    /// The text before the top-level `:`.
    pub condition: ArbitraryDeclarationValue,
    /// The text after it, which is empty when the value is omitted.
    pub value: ArbitraryDeclarationValue,
}

/// Data specific to an `if()` function.
#[derive(Clone, Debug, MallocSizeOf, PartialEq, ToShmem)]
pub struct IfFunction {
    /// The branches, in order.
    pub branches: ThinVec<IfBranch>,
}

/// An `if()` branch condition ends before a top-level `:` or `;`. A top-level `!`, comma or `{}`
/// block ends it too, and then breaks the branch, which needs a `:` there (css-values-5 §8.3: the
/// first `<declaration-value>` of `<if-args-branch>` excludes top-level colons, alongside the
/// commas and `{}` blocks every free-form production excludes, §3.1.1).
struct IfConditionEnd;

impl ValueEnd for IfConditionEnd {
    const EXAMINES_TOKENS: bool = true;

    fn ends_before(token: &Token) -> bool {
        matches!(
            token,
            Token::Colon
                | Token::Semicolon
                | Token::Delim('!')
                | Token::Comma
                | Token::CurlyBracketBlock
        )
    }
}

impl IfFunction {
    /// A reference to `if()` reads custom properties through its `style()` tests, which `VAR`
    /// stands for.
    pub const REFERENCE_FLAGS: ReferenceFlags = ReferenceFlags::VAR;

    /// Of the flags of the branches, only which kinds of substitution function they hold bubble
    /// up. The non-custom (font-relative unit) dependencies of a branch count only once the
    /// custom-property dependency walk reaches that branch, so a branch that is not taken does not
    /// make a registered property depend on the font.
    pub const NESTED_FLAGS: ReferenceFlags = ReferenceFlags::ATTR
        .union(ReferenceFlags::ENV)
        .union(ReferenceFlags::VAR);

    /// Parses the `if()` function arguments according to its argument grammar (css-values-5 §8.3):
    ///
    /// ```text
    /// <if-args> = if( [ <if-args-branch> ; ]* <if-args-branch> ;? )
    /// <if-args-branch> = <declaration-value> : <declaration-value>?
    /// ```
    ///
    /// where the first `<declaration-value>` also excludes top-level `:`. A value may contain
    /// top-level commas and `{}` blocks.
    pub fn parse(
        input: &mut Parser,
        context: &mut SubstitutionParserContext,
    ) -> Result<Self, ParseError> {
        let mut branches = ThinVec::new();
        loop {
            let Some(condition) = parse_branch_half(input, context, parse_condition)? else {
                // An empty condition, which includes empty arguments. After at least one branch,
                // this is the end of arguments that end with the optional `;`.
                if !branches.is_empty() && input.is_exhausted() {
                    return Ok(Self { branches });
                }
                return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError));
            };
            input.expect_colon()?;
            let value = match parse_branch_half(input, context, |input, context| {
                ArbitraryDeclarationValue::parse_internal(input, context, Delimiter::None)
            })? {
                Some(value) => value,
                None => {
                    let at = offset(input.position(), context);
                    ArbitraryDeclarationValue {
                        start: at,
                        end: at,
                        first_token_type: TokenSerializationType::Nothing,
                        last_token_type: TokenSerializationType::Nothing,
                        references: References::default(),
                    }
                },
            };
            branches.push(IfBranch { condition, value });
            match input.next_including_whitespace_and_comments() {
                Ok(&Token::Semicolon) => {},
                Err(..) => return Ok(Self { branches }),
                // A value ends before a top-level `;` or `!`, and `!` is invalid there.
                Ok(..) => return Err(ParseError::custom(StyleParseErrorKind::UnspecifiedError)),
            }
        }
    }

    /// Replaces the `if()` function with its substitution value: css-values-5 §8.3, "replace an
    /// if() function".
    ///
    /// Each branch's condition is substituted and parsed in turn, and evaluated against the
    /// element's custom properties; the first true one has its value substituted and returned.
    /// When none is true, the result is the empty token stream. A condition that fails to parse
    /// skips its branch.
    pub fn replace<'a>(
        &'a self,
        source: &'a VariableValue,
        context: &mut SubstitutionReplacementContext<'a, '_, '_, '_>,
    ) -> Result<Substitution<'a>, ()> {
        // css-values-5 §8.7.2: the substitution is attr()-tainted if any attr()-tainted value was
        // involved in creating it, which is the text of every condition taken up to the chosen
        // one and every value their tests read.
        let mut attr_tainted = false;
        for branch in self.branches.iter() {
            let (condition, condition_attr_tainted) = branch.condition(source, context);
            attr_tainted |= condition_attr_tainted;
            let Some(condition) = condition else {
                continue;
            };
            let subject = resolve_queried_properties(&condition, context);
            let matches = condition.matches(
                context.computed_context,
                &subject,
                &source.url_data,
                context.attribute_tracker,
            );
            attr_tainted |= subject.attr_tainted.get();
            if !matches {
                continue;
            }
            let mut value = context.substitute_declaration_value(&branch.value, source)?;
            value.attr_tainted |= attr_tainted;
            return Ok(value);
        }
        Ok(Substitution {
            attr_tainted,
            ..Substitution::default()
        })
    }

    /// Calls `f` for each arbitrary declaration value nested in the function: the condition and
    /// the value of every branch.
    pub fn for_each_unparsed_value<F>(&self, mut f: F)
    where
        F: FnMut(&ArbitraryDeclarationValue),
    {
        for branch in self.branches.iter() {
            f(&branch.condition);
            f(&branch.value);
        }
    }
}

impl IfBranch {
    /// Substitutes this branch's condition and parses the result as an `<if-condition>`:
    /// css-values-5 §8.3, "replace an if() function", step 1. `None` is a parse failure, which
    /// skips the branch. The flag, returned either way, is whether the condition's text was
    /// attr()-tainted.
    ///
    /// When a substitution function in the condition substitutes to the guaranteed-invalid value,
    /// the condition is parsed with its substitution functions left in place instead. A test that
    /// holds one then decides alone: a `style()` feature value substitutes again when the feature
    /// is evaluated, and fails there, which makes that feature false; anywhere else, the test does
    /// not parse. This is the reading the web-platform tests take (`if-cycle.html`:
    /// `style(not (--x: var(--y)))` with `--y` guaranteed-invalid is true); the specification's
    /// text does not say how the guaranteed-invalid value parses.
    pub(crate) fn condition<'a>(
        &'a self,
        source: &'a VariableValue,
        context: &mut SubstitutionReplacementContext<'a, '_, '_, '_>,
    ) -> (Option<IfCondition>, bool) {
        let substituted = context.substitute_declaration_value(&self.condition, source);
        let (text, attr_tainted) = match substituted {
            Ok(ref condition) => (&*condition.css, condition.attr_tainted),
            Err(()) => (
                &source.css[self.condition.start.get()..self.condition.end.get()],
                self.condition
                    .references
                    .flags
                    .intersects(ReferenceFlags::ATTR),
            ),
        };
        let parsed =
            IfCondition::parse(text, &source.url_data, context.computed_context.quirks_mode);
        (parsed, attr_tainted)
    }
}

/// The offset of `position` in the value being parsed.
fn offset(position: SourcePosition, context: &SubstitutionParserContext) -> num::NonZeroUsize {
    num::NonZeroUsize::new(position.byte_index() - context.input_start.byte_index()).unwrap()
}

/// Parses the condition of an `if()` branch, up to where `IfConditionEnd` ends it.
fn parse_condition(
    input: &mut Parser,
    context: &mut SubstitutionParserContext,
) -> Result<ArbitraryDeclarationValue, ParseError> {
    let start = offset(input.position(), context);
    let mut references = References::default();
    let (first_token_type, last_token_type) =
        parse_declaration_value_block_until::<IfConditionEnd>(input, context, &mut references)?;
    Ok(ArbitraryDeclarationValue {
        start,
        end: offset(input.position(), context),
        first_token_type,
        last_token_type,
        references,
    })
}

/// Parses one half of an `if()` branch with `parse`, after leading whitespace. `None` when it
/// holds no token besides whitespace and comments.
fn parse_branch_half<'i, 'c>(
    input: &mut Parser<'i>,
    context: &mut SubstitutionParserContext<'c>,
    parse: impl FnOnce(
        &mut Parser<'i>,
        &mut SubstitutionParserContext<'c>,
    ) -> Result<ArbitraryDeclarationValue, ParseError>,
) -> Result<Option<ArbitraryDeclarationValue>, ParseError> {
    loop {
        let state = input.state();
        match input.next_including_whitespace_and_comments() {
            Ok(&Token::WhiteSpace(_)) => continue,
            _ => {
                input.reset(&state);
                break;
            },
        }
    }
    let start_position = input.position();
    let value = parse(input, context)?;
    if Parser::new(input.slice_from(start_position)).is_exhausted() {
        return Ok(None);
    }
    Ok(Some(value))
}

/// The subject of a `style()` test inside `if()`: the element whose declaration is being
/// substituted, with its custom properties as resolved so far.
pub(crate) struct ElementStyleQuery<'a> {
    substitution_functions: &'a ComputedSubstitutionFunctions,
    /// Queried custom properties that were still unresolved in `substitution_functions`, resolved
    /// for this test.
    resolved: SmallVec<[(Name, Option<ComputedRegisteredValue>); 1]>,
    /// Queried custom properties whose substitution is in progress.
    cyclic: SmallVec<[Name; 1]>,
    /// Whether any value the tests read, or substituted while evaluating, was attr()-tainted.
    attr_tainted: Cell<bool>,
}

impl<'a> ElementStyleQuery<'a> {
    /// A subject whose queried custom properties are all resolved in `substitution_functions`.
    pub(crate) fn new(substitution_functions: &'a ComputedSubstitutionFunctions) -> Self {
        Self {
            substitution_functions,
            resolved: SmallVec::new(),
            cyclic: SmallVec::new(),
            attr_tainted: Cell::new(false),
        }
    }
}

impl ElementStyleQuery<'_> {
    fn note_value_read(&self, value: Option<&ComputedRegisteredValue>) {
        if value.is_some_and(|value| value.attr_tainted) {
            self.note_attr_taint();
        }
    }
}

impl StyleQuerySubject for ElementStyleQuery<'_> {
    fn exists(&self, _: &computed::Context) -> bool {
        true
    }

    fn custom_property<'b>(
        &'b self,
        _: &'b computed::Context,
        registration: &PropertyDescriptors,
        name: &Name,
    ) -> Option<&'b ComputedRegisteredValue> {
        let value = match self.resolved.iter().find(|(resolved, _)| resolved == name) {
            Some((_, value)) => value.as_ref(),
            None => self.substitution_functions.get_var(registration, name),
        };
        self.note_value_read(value);
        value
    }

    fn inherited_custom_property<'b>(
        &'b self,
        ctx: &'b computed::Context,
        registration: &PropertyDescriptors,
        name: &Name,
    ) -> Option<Option<&'b ComputedRegisteredValue>> {
        if ctx.is_root_element() {
            // The root inherits the registered initial values.
            let stylist = ctx.builder.stylist?;
            return Some(
                stylist
                    .get_custom_property_initial_values()
                    .get(registration, name),
            );
        }
        if !registration.inherits() {
            // This style now reads the parent's value of a property that does not inherit. A
            // change to the parent's non-inherited properties only recascades the children that
            // say so, the way an explicit `inherit` of a reset property says so.
            ctx.builder
                .add_flags(ComputedValueFlags::INHERITS_RESET_STYLE);
        }
        let value = ctx.inherited_custom_properties().get(registration, name);
        self.note_value_read(value);
        Some(value)
    }

    fn substitution_functions(&self, _: &computed::Context) -> ComputedSubstitutionFunctions {
        self.substitution_functions.clone()
    }

    fn is_cyclic(&self, name: &Name) -> bool {
        self.cyclic.contains(name)
    }

    fn note_attr_taint(&self) {
        self.attr_tainted.set(true);
    }

    /// css-conditional-5 §6.2: CSS-wide keywords that do not depend on the cascade compute with
    /// respect to the subject, like other values.
    fn unset_follows_inheritance(&self) -> bool {
        true
    }

    /// css-conditional-5 §6.2: a feature without a value is true when the computed value differs
    /// from the initial value.
    fn boolean_compares_with_initial(&self) -> bool {
        true
    }

    /// A feature whose value substitutes to the guaranteed-invalid value is false.
    fn invalid_value_matches(&self, _: Option<&ComputedRegisteredValue>) -> bool {
        false
    }
}

/// The subject a `style()` test in `condition` reads, for a substitution that is not ordered by
/// the custom-property dependency graph.
///
/// When a prioritary property is applied in the middle of custom-property resolution, a custom
/// property the condition queries can still hold its unsubstituted value. Such a value is
/// substituted here the way `var()` substitutes it, under the same guard: a property whose
/// substitution is already in progress is cyclic, and testing it is false (css-values-5 §8.3).
fn resolve_queried_properties<'a>(
    condition: &IfCondition,
    context: &mut SubstitutionReplacementContext<'a, '_, '_, '_>,
) -> ElementStyleQuery<'a> {
    let substitution_functions = context.substitution_functions;
    let mut subject = ElementStyleQuery::new(substitution_functions);
    let mut queried = SmallVec::<[Name; 2]>::new();
    condition.for_each_queried_property(&mut |name| queried.push(name.clone()));
    for name in queried {
        let registration = context.stylist.get_custom_property_registration(&name);
        let Some(unresolved) = substitution_functions
            .get_var(registration, &name)
            .and_then(|value| value.as_universal())
            .filter(|value| value.has_references())
        else {
            continue;
        };
        if context.seen.contains(&name) {
            subject.cyclic.push(name);
            continue;
        }
        let resolved =
            VarFunction::resolve_custom_property(&name, context).and_then(|substitution| {
                substitution
                    .into_value(
                        &unresolved.url_data,
                        registration,
                        context.computed_context,
                        /* property_id */ None,
                    )
                    .ok()
            });
        subject.resolved.push((name, resolved));
    }
    subject
}
