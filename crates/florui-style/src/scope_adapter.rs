//! Rewrites a `stylesheet_scoped!` declaration's CSS text before Stylo
//! ever parses it: every class selector's ident gets its scope's
//! [`StyleScope::suffix`] appended (`.box` -> `.box--a1b2c3d4`), so
//! two components that both declare `.box` compile to distinct, non-
//! colliding selectors, matching how `view!`'s `scope={...}` directive
//! suffixes the *elements'* own `class` attribute (`florui`'s
//! `apply_scope_to_class_attr`) — both sides apply the exact same suffix
//! format, so they agree without either depending on the other's code.
//!
//! `:global(<selector>)` unwraps to `<selector>`, copied through
//! unmodified — the documented escape hatch out of scoping.
//!
//! Only simple class selectors (`.name`) are rewritten, and only where a
//! selector is read: in the selector of a rule, whether it is at the top,
//! nested in another rule, or inside the block of `@media`, `@supports`,
//! `@container`, `@layer` or `@starting-style`, and in the arguments of the
//! functions that take selectors, such as `:not()` and `:has()`. All of them
//! matter, because the elements of a scoped component carry only the suffixed
//! class name: one left as written cannot match them.
//!
//! Declarations, the preludes of at-rules (`@layer a.b` names a layer) and
//! the blocks of other at-rules are copied through, and so is everything
//! else, including an attribute selector's value string (`[href=".pdf"]`),
//! which real tokenization (not a naive text search) never misreads as a
//! class selector.
//!
//! Uses `cssparser` directly (the same tokenizer Stylo itself is built
//! on), the same approach `height_media_adapter` uses for its own
//! pre-parse text rewrite. Parenthesized content that must be *removed*
//! (the `:global(...)` wrapper) needs `Parser::parse_nested_block` to find
//! the true matching close paren — a flat token loop that tries to strip
//! a wrapper by hand desyncs the moment cssparser auto-skips an unentered
//! nested block.

use std::borrow::Cow;

use cssparser::{Parser, ParserInput, Token};
use florui::StyleScope;

/// See the module doc. Returns `css` unchanged (borrowed, no allocation)
/// when it contains no class selector or `:global(` to rewrite.
pub(crate) fn scope_class_selectors(css: &str, scope: StyleScope) -> Cow<'_, str> {
    let suffix = scope.suffix();
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    let mut replacements: Vec<(usize, usize, String)> = Vec::new();
    scan_rules(&mut parser, &suffix, &mut replacements);

    if replacements.is_empty() {
        return Cow::Borrowed(css);
    }
    let mut out = String::with_capacity(css.len());
    let mut cursor = 0;
    for (start, end, replacement) in replacements {
        out.push_str(&css[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
    }
    out.push_str(&css[cursor..]);
    Cow::Owned(out)
}

/// At-rules whose block holds what the block around them does (rules, and
/// inside a rule declarations too), so the selectors in it are scoped like any
/// other. The blocks of the rest (`@keyframes`, `@font-face`) hold none.
const GROUPING_AT_RULES: [&str; 5] = ["media", "supports", "container", "layer", "starting-style"];

/// Functions of a selector whose arguments are selectors themselves. The
/// arguments of others, such as `:lang()`, are not, so a dot there is no class.
const SELECTOR_FUNCTIONS: [&str; 7] = [
    "is",
    "not",
    "where",
    "has",
    "nth-child",
    "nth-last-child",
    "-webkit-any",
];

fn is_one_of(name: &str, names: &[&str]) -> bool {
    names.iter().any(|known| name.eq_ignore_ascii_case(known))
}

/// The rewrites found, each a `(start, end, replacement)` span. A zero-width
/// span (`start == end`) is a pure insertion (the scope suffix right after a
/// class ident); a non-empty span with an empty replacement is a deletion (the
/// `:global(` wrapper and its matching `)`).
type Replacements = Vec<(usize, usize, String)>;

/// What reads the block of a rule or of a grouping at-rule.
type Scan = fn(&mut Parser, &str, &mut Replacements);

/// Walks a list of rules: the whole sheet, or the block of a grouping at-rule
/// that is not inside a rule.
fn scan_rules(parser: &mut Parser, suffix: &str, replacements: &mut Replacements) {
    loop {
        let before = parser.state();
        let Ok(token) = parser.next().cloned() else {
            break;
        };
        match token {
            Token::AtKeyword(name) => {
                let inside = is_one_of(&name, &GROUPING_AT_RULES).then_some(scan_rules as Scan);
                skip_at_rule(parser, inside, suffix, replacements);
            }
            // `<!--` and `-->` may stand between rules and are part of none: taken
            // for the start of a selector, one would swallow the at-rule after it.
            Token::CDO | Token::CDC => {}
            _ => {
                parser.reset(&before);
                scan_selector(parser, suffix, replacements);
            }
        }
    }
}

/// Walks the block of a style rule, which holds declarations and, nested
/// between them, rules whose selectors need the suffix like any other.
fn scan_block(parser: &mut Parser, suffix: &str, replacements: &mut Replacements) {
    loop {
        let before = parser.state();
        let Ok(token) = parser.next().cloned() else {
            break;
        };
        match token {
            Token::Semicolon => {}
            Token::AtKeyword(name) => {
                let inside = is_one_of(&name, &GROUPING_AT_RULES).then_some(scan_block as Scan);
                skip_at_rule(parser, inside, suffix, replacements);
            }
            _ => {
                parser.reset(&before);
                if starts_a_rule(parser) {
                    parser.reset(&before);
                    scan_selector(parser, suffix, replacements);
                }
            }
        }
    }
}

/// Whether what `parser` is at, in the block of a rule, is a nested rule, which
/// reaches its `{` before any `;`, and not a declaration. The value of a custom
/// property may hold braces, so its name settles it. A declaration is read to
/// its end; a rule is left part read, for the caller to go back over.
fn starts_a_rule(parser: &mut Parser) -> bool {
    let mut first = true;
    let mut custom_name = false;
    let mut declaration = false;
    while let Ok(token) = parser.next().cloned() {
        match token {
            Token::Semicolon => return false,
            Token::CurlyBracketBlock if !declaration => return true,
            Token::Ident(ref name) if first => custom_name = name.starts_with("--"),
            Token::Colon if custom_name => declaration = true,
            _ => custom_name = false,
        }
        first = false;
    }
    false
}

/// Passes over an at-rule, from after its name: the prelude as written, then
/// the block, which is read by `inside` if there is one.
fn skip_at_rule(
    parser: &mut Parser,
    inside: Option<Scan>,
    suffix: &str,
    replacements: &mut Replacements,
) {
    while let Ok(token) = parser.next().cloned() {
        match token {
            Token::Semicolon => return,
            Token::CurlyBracketBlock => {
                if let Some(scan) = inside {
                    let _ = parser.parse_nested_block::<_, (), ()>(|inner| {
                        scan(inner, suffix, replacements);
                        Ok(())
                    });
                }
                return;
            }
            _ => {}
        }
    }
}

/// Walks a selector, up to and including the block of its rule, or to the end
/// of the arguments of a selector function.
fn scan_selector(parser: &mut Parser, suffix: &str, replacements: &mut Replacements) {
    let mut prev_was_dot = false;
    let mut colon_start: Option<usize> = None;

    loop {
        let start = parser.position().byte_index();
        let Ok(token) = parser.next_including_whitespace_and_comments().cloned() else {
            break;
        };

        match &token {
            Token::CurlyBracketBlock => {
                let _ = parser.parse_nested_block::<_, (), ()>(|inner| {
                    scan_block(inner, suffix, replacements);
                    Ok(())
                });
                break;
            }
            Token::Colon => {
                colon_start = Some(start);
                prev_was_dot = false;
                continue;
            }
            Token::Function(name)
                if name.eq_ignore_ascii_case("global") && colon_start.is_some() =>
            {
                let wrapper_start = colon_start.expect("just checked is_some");
                let function_end = parser.position().byte_index();
                // Contents are copied through unmodified — not scanned, since
                // `:global(...)`'s whole point is to leave everything inside
                // it untouched.
                let _ = parser.parse_nested_block::<_, (), ()>(|_inner| Ok(()));
                let after_close_paren = parser.position().byte_index();
                replacements.push((wrapper_start, function_end, String::new()));
                replacements.push((after_close_paren - 1, after_close_paren, String::new()));
                prev_was_dot = false;
            }
            Token::Function(name) if is_one_of(name, &SELECTOR_FUNCTIONS) => {
                let _ = parser.parse_nested_block::<_, (), ()>(|inner| {
                    scan_selector(inner, suffix, replacements);
                    Ok(())
                });
                prev_was_dot = false;
            }
            Token::Delim('.') => {
                prev_was_dot = true;
            }
            Token::Ident(_) if prev_was_dot => {
                let end = parser.position().byte_index();
                replacements.push((end, end, suffix.to_string()));
                prev_was_dot = false;
            }
            _ => {
                prev_was_dot = false;
            }
        }
        colon_start = None;
    }
}

#[cfg(test)]
mod tests {
    use florui::StyleScope;

    use super::*;

    const SCOPE: StyleScope = StyleScope(0xa1b2c3d4);

    #[test]
    fn a_stylesheet_with_no_class_selector_is_returned_unchanged_and_unallocated() {
        let css = "* { color: red; }";
        let result = scope_class_selectors(css, SCOPE);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(&*result, css);
    }

    #[test]
    fn a_simple_class_selector_gets_the_suffix() {
        let result = scope_class_selectors(".box { color: red; }", SCOPE);
        assert_eq!(&*result, ".box--a1b2c3d4 { color: red; }");
    }

    #[test]
    fn a_pseudo_class_composes_correctly() {
        let result = scope_class_selectors(".box:hover { color: red; }", SCOPE);
        assert_eq!(&*result, ".box--a1b2c3d4:hover { color: red; }");
    }

    #[test]
    fn a_descendant_combinator_scopes_both_sides() {
        let result = scope_class_selectors(".card .box { color: red; }", SCOPE);
        assert_eq!(&*result, ".card--a1b2c3d4 .box--a1b2c3d4 { color: red; }");
    }

    #[test]
    fn multiple_classes_on_one_compound_selector_all_get_scoped() {
        let result = scope_class_selectors(".box.active { color: red; }", SCOPE);
        assert_eq!(&*result, ".box--a1b2c3d4.active--a1b2c3d4 { color: red; }");
    }

    #[test]
    fn global_unwraps_its_selector_untouched() {
        let result = scope_class_selectors(":global(.escape-hatch) { color: green; }", SCOPE);
        assert_eq!(&*result, ".escape-hatch { color: green; }");
    }

    #[test]
    fn global_leaves_a_multi_class_selector_inside_it_untouched() {
        let result = scope_class_selectors(":global(.a .b) { color: green; }", SCOPE);
        assert_eq!(&*result, ".a .b { color: green; }");
    }

    #[test]
    fn an_attribute_selector_value_containing_a_dot_is_never_misread_as_a_class() {
        let css = "[href=\".pdf\"] { color: black; }";
        let result = scope_class_selectors(css, SCOPE);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(&*result, css);
    }

    #[test]
    fn rules_inside_grouping_at_rules_are_scoped() {
        let css = "@media (min-width: 1px) { @supports (display: flex) { .box { margin: .5em; } } } \
                   @container (min-width: 10px) { .card { color: red; } } \
                   @layer base { .low { color: red; } } .after { color: red; }";
        let expected = "@media (min-width: 1px) { @supports (display: flex) { .box--a1b2c3d4 { margin: .5em; } } } \
                        @container (min-width: 10px) { .card--a1b2c3d4 { color: red; } } \
                        @layer base { .low--a1b2c3d4 { color: red; } } .after--a1b2c3d4 { color: red; }";
        assert_eq!(&*scope_class_selectors(css, SCOPE), expected);
    }

    #[test]
    fn class_names_inside_selector_functions_are_scoped() {
        let css = ".a:is(.b, .c):not(.d):where(.e):has(> .f):nth-child(2 of .g) { color: red; }";
        let expected = ".a--a1b2c3d4:is(.b--a1b2c3d4, .c--a1b2c3d4):not(.d--a1b2c3d4):where(.e--a1b2c3d4)\
                        :has(> .f--a1b2c3d4):nth-child(2 of .g--a1b2c3d4) { color: red; }";
        assert_eq!(&*scope_class_selectors(css, SCOPE), expected);
    }

    #[test]
    fn global_is_unwrapped_inside_at_rules_and_selector_functions() {
        let css =
            "@media screen { :global(.x) { color: red; } .y:not(:global(.z)) { color: red; } }";
        let expected = "@media screen { .x { color: red; } .y--a1b2c3d4:not(.z) { color: red; } }";
        assert_eq!(&*scope_class_selectors(css, SCOPE), expected);
    }

    #[test]
    fn what_is_not_a_selector_is_left_alone() {
        let css = "@layer base.extra, theme; \
                   @keyframes fade { from { opacity: .5; } to { opacity: 1; } } \
                   @font-face { font-family: a; src: url(.fonts/a.ttf); }";
        assert_eq!(&*scope_class_selectors(css, SCOPE), css);
    }

    #[test]
    fn selectors_of_nested_rules_are_scoped() {
        let css = ".a { color: red; .b { color: red; } a:hover .g { color: red; } & .c { color: red } > .d { color: red; } \
                   @media screen { color: red; :global(.e) & .f { color: red; } } }";
        let expected = ".a--a1b2c3d4 { color: red; .b--a1b2c3d4 { color: red; } a:hover .g--a1b2c3d4 { color: red; } & .c--a1b2c3d4 { color: red } \
                        > .d--a1b2c3d4 { color: red; } \
                        @media screen { color: red; .e & .f--a1b2c3d4 { color: red; } } }";
        assert_eq!(&*scope_class_selectors(css, SCOPE), expected);
    }

    #[test]
    fn declaration_values_in_a_rule_are_left_as_written() {
        let css = ".a { --x: .b; --y: { .c {} }; margin: .5em }";
        let expected = ".a--a1b2c3d4 { --x: .b; --y: { .c {} }; margin: .5em }";
        assert_eq!(&*scope_class_selectors(css, SCOPE), expected);
    }

    #[test]
    fn an_at_rule_between_html_comment_marks_is_still_entered() {
        let css = "<!-- @media screen { .a { color: red; } } -->";
        let expected = "<!-- @media screen { .a--a1b2c3d4 { color: red; } } -->";
        assert_eq!(&*scope_class_selectors(css, SCOPE), expected);
    }

    #[test]
    fn two_different_scopes_never_produce_the_same_selector_for_the_same_class() {
        let other = StyleScope(0xdeadbeef);
        let a = scope_class_selectors(".box { color: red; }", SCOPE);
        let b = scope_class_selectors(".box { color: red; }", other);
        assert_ne!(a, b);
    }
}
