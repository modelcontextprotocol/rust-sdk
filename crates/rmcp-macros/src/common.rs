//! Common utilities shared between different macro implementations

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{
    Attribute, Expr, FnArg, Ident, ImplItem, ImplItemFn, ItemImpl, Meta, Signature, Token, Type,
    parse::ParseStream, punctuated::Punctuated,
};

/// Parse a None expression
pub fn none_expr() -> syn::Result<Expr> {
    syn::parse2::<Expr>(quote! { None })
}

enum DocLine {
    Literal { text: String, span: Span },
    Macro(Expr),
}

fn leading_indent(line: &str) -> &str {
    let len = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    &line[..len]
}

fn common_prefix<'a>(a: &'a str, b: &str) -> &'a str {
    let len = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    &a[..len]
}

/// Extract documentation from `#[doc = ...]` attributes, preserving blank lines
/// and relative indentation while stripping common leading indentation and
/// leading/trailing blank lines.
pub fn extract_doc_comments(attrs: &[Attribute]) -> syn::Result<Option<Expr>> {
    let mut lines = Vec::new();

    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        let Meta::NameValue(name_value) = &attr.meta else {
            continue;
        };

        match &name_value.value {
            // Preserve macros such as `include_str!(...)`
            expr @ Expr::Macro(_) => lines.push(DocLine::Macro(expr.clone())),
            Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(lit_str),
                ..
            }) => {
                let value = lit_str.value();
                let span = lit_str.span();
                for line in value.split('\n') {
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    lines.push(DocLine::Literal {
                        text: line.to_string(),
                        span,
                    });
                }
            }
            _ => {}
        }
    }

    let is_blank =
        |line: &DocLine| matches!(line, DocLine::Literal { text, .. } if text.trim().is_empty());

    let Some(start) = lines.iter().position(|line| !is_blank(line)) else {
        return Ok(None);
    };
    let Some(end) = lines.iter().rposition(|line| !is_blank(line)) else {
        return Ok(None);
    };
    let lines = &lines[start..=end];

    let common_indent = lines
        .iter()
        .filter_map(|line| match line {
            DocLine::Literal { text, .. } if !text.trim().is_empty() => Some(leading_indent(text)),
            _ => None,
        })
        .reduce(common_prefix)
        .unwrap_or("");

    let mut parts: Vec<Expr> = Vec::new();
    let mut current_lit: Option<(String, Span)> = None;

    for line in lines {
        match line {
            DocLine::Literal { text, span } => {
                let normalized = if text.trim().is_empty() {
                    ""
                } else {
                    text.strip_prefix(common_indent).unwrap_or(text)
                };
                match &mut current_lit {
                    Some((buf, _)) => {
                        buf.push('\n');
                        buf.push_str(normalized);
                    }
                    None => {
                        current_lit = Some((normalized.to_string(), *span));
                    }
                }
            }
            DocLine::Macro(expr) => {
                if let Some((buf, span)) = current_lit.take() {
                    parts.push(Expr::Lit(syn::ExprLit {
                        attrs: Vec::new(),
                        lit: syn::Lit::Str(syn::LitStr::new(&buf, span)),
                    }));
                }
                parts.push(expr.clone());
            }
        }
    }

    if let Some((buf, span)) = current_lit {
        parts.push(Expr::Lit(syn::ExprLit {
            attrs: Vec::new(),
            lit: syn::Lit::Str(syn::LitStr::new(&buf, span)),
        }));
    }

    if parts.is_empty() {
        return Ok(None);
    }
    if parts.len() == 1 {
        return Ok(parts.pop());
    }

    let mut args = Vec::with_capacity(parts.len() * 2 - 1);
    for (i, part) in parts.into_iter().enumerate() {
        if i > 0 {
            args.push(quote! { "\n" });
        }
        args.push(quote! { #part });
    }
    syn::parse2::<Expr>(quote! { concat!(#(#args),*) }).map(Some)
}

/// Find Parameters<T> type in function signature
/// Returns the full Parameters<T> type if found
pub fn find_parameters_type_in_sig(sig: &Signature) -> Option<Box<Type>> {
    sig.inputs.iter().find_map(|input| {
        if let FnArg::Typed(pat_type) = input
            && let Type::Path(type_path) = &*pat_type.ty
            && type_path
                .path
                .segments
                .last()
                .is_some_and(|type_name| type_name.ident == "Parameters")
        {
            return Some(pat_type.ty.clone());
        }
        None
    })
}

/// Find Parameters<T> type in ImplItemFn
pub fn find_parameters_type_impl(fn_item: &ImplItemFn) -> Option<Box<Type>> {
    find_parameters_type_in_sig(&fn_item.sig)
}

/// Check whether an `impl` block already contains a method with the given name.
pub fn has_method(name: &str, item_impl: &ItemImpl) -> bool {
    item_impl.items.iter().any(|item| match item {
        ImplItem::Fn(func) => func.sig.ident == name,
        _ => false,
    })
}

/// Check whether an `impl` block carries a sibling handler attribute (e.g.
/// `#[prompt_handler]` visible from within `#[tool_handler]`).
///
/// Matches both bare (`prompt_handler`) and path-qualified (`rmcp::prompt_handler`) forms.
pub fn has_sibling_handler(item_impl: &ItemImpl, handler_name: &str) -> bool {
    item_impl.attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|seg| seg.ident == handler_name)
    })
}

/// Find methods with a direct router annotation, including path-qualified forms.
pub fn router_methods<'a>(
    item_impl: &'a ItemImpl,
    marker: &'a str,
) -> impl Iterator<Item = &'a ImplItemFn> {
    item_impl.items.iter().filter_map(move |item| {
        let ImplItem::Fn(method) = item else {
            return None;
        };
        method
            .attrs
            .iter()
            .any(|attr| {
                attr.path()
                    .segments
                    .last()
                    .is_some_and(|segment| segment.ident == marker)
            })
            .then_some(method)
    })
}

pub fn router_body<'a>(
    constructor: TokenStream,
    methods: impl IntoIterator<Item = &'a ImplItemFn>,
    marker: &str,
) -> syn::Result<TokenStream> {
    let router = Ident::new("__rmcp_router", Span::mixed_site());
    let mut registrations = Vec::new();
    for method in methods {
        let handler = &method.sig.ident;
        let metadata = format_ident!("{handler}_{marker}_attr");
        let mut cfg_attrs = Vec::new();
        for attr in &method.attrs {
            if let Some(meta) = configuration_meta(&attr.meta)? {
                cfg_attrs.push(quote! { #[#meta] });
            }
        }
        registrations.push(quote! {
            #(#cfg_attrs)*
            let #router = #router.with_route((Self::#metadata(), Self::#handler));
        });
    }
    Ok(quote! {
        let #router = #constructor;
        #(#registrations)*
        #router
    })
}

// Keep only configuration attributes. A cfg_attr can also contain method-only
// attributes such as inline, which must stay on the original method.
fn configuration_meta(meta: &Meta) -> syn::Result<Option<TokenStream>> {
    if meta.path().is_ident("cfg") {
        return Ok(Some(quote! { #meta }));
    }
    let Meta::List(list) = meta else {
        return Ok(None);
    };
    if !list.path.is_ident("cfg_attr") {
        return Ok(None);
    }
    let (condition, nested_attrs) = list.parse_args_with(|input: ParseStream<'_>| {
        let condition = input.parse::<Expr>()?;
        input.parse::<Token![,]>()?;
        let attrs = Punctuated::<Meta, Token![,]>::parse_terminated(input)?;
        Ok((condition, attrs))
    })?;
    let mut gates = Vec::new();
    for attr in nested_attrs {
        if let Some(gate) = configuration_meta(&attr)? {
            gates.push(gate);
        }
    }
    Ok((!gates.is_empty()).then(|| quote! { cfg_attr(#condition, #(#gates),*) }))
}

#[cfg(test)]
mod test {
    use syn::{ExprLit, ItemFn, Lit, parse_quote};

    use super::*;

    fn extract_str(item: ItemFn) -> Option<String> {
        let expr = extract_doc_comments(&item.attrs).expect("extract_doc_comments failed")?;
        match expr {
            Expr::Lit(ExprLit {
                lit: Lit::Str(lit), ..
            }) => Some(lit.value()),
            other => panic!("expected string literal expr, got: {}", quote! { #other }),
        }
    }

    #[test]
    fn extract_doc_comments_preserves_blank_lines_and_code_block_indentation() {
        let item: ItemFn = parse_quote! {
            /// Run a shell command.
            ///
            /// Returns stdout. Example:
            ///
            /// ```python
            /// for f in files:
            ///     print(f)
            /// ```
            fn run() {}
        };
        assert_eq!(
            extract_str(item).as_deref(),
            Some(
                "Run a shell command.\n\nReturns stdout. Example:\n\n```python\nfor f in files:\n    print(f)\n```"
            )
        );
    }

    #[test]
    fn extract_doc_comments_preserves_nested_lists() {
        let item: ItemFn = parse_quote! {
            /// Supported modes:
            ///
            /// - fast
            ///   - cached
            ///     - memory
            ///   - uncached
            /// - thorough
            fn modes() {}
        };
        assert_eq!(
            extract_str(item).as_deref(),
            Some("Supported modes:\n\n- fast\n  - cached\n    - memory\n  - uncached\n- thorough")
        );
    }

    #[test]
    fn extract_doc_comments_trims_only_outer_blank_lines() {
        let item: ItemFn = parse_quote! {
            ///
            #[doc = "   "]
            /// First paragraph.
            #[doc = "   "]
            /// Second paragraph.
            ///
            ///
            /// Third paragraph.
            ///
            #[doc = "  "]
            fn paragraphs() {}
        };
        assert_eq!(
            extract_str(item).as_deref(),
            Some("First paragraph.\n\nSecond paragraph.\n\n\nThird paragraph.")
        );
    }

    #[test]
    fn extract_doc_comments_returns_none_for_missing_or_blank_only_docs() {
        let no_docs: ItemFn = parse_quote! {
            fn plain() {}
        };
        assert_eq!(extract_str(no_docs), None);

        let blank_only: ItemFn = parse_quote! {
            ///
            #[doc = "   "]
            #[doc = "\t"]
            fn blank() {}
        };
        assert_eq!(extract_str(blank_only), None);

        let non_value_doc: ItemFn = parse_quote! {
            #[allow(unused)]
            #[doc(hidden)]
            fn hidden() {}
        };
        assert_eq!(extract_str(non_value_doc), None);
    }

    #[test]
    fn extract_doc_comments_strips_common_indentation() {
        let no_leading_space: ItemFn = parse_quote! {
            ///First line
            ///  Indented two spaces
            fn tight() {}
        };
        assert_eq!(
            extract_str(no_leading_space).as_deref(),
            Some("First line\n  Indented two spaces")
        );

        let indented_first_line: ItemFn = parse_quote! {
            ///     indented code
            /// normal line
            fn indented_first() {}
        };
        assert_eq!(
            extract_str(indented_first_line).as_deref(),
            Some("    indented code\nnormal line")
        );

        let block_comment: ItemFn = parse_quote! {
            #[doc = "\n    First paragraph.\n\n    ```rust\n    fn main() {\n        println!(\"hi\");\n    }\n    ```\n"]
            fn block() {}
        };
        assert_eq!(
            extract_str(block_comment).as_deref(),
            Some("First paragraph.\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```")
        );

        let single_extra_spaces: ItemFn = parse_quote! {
            #[doc = "   Single line"]
            fn single() {}
        };
        assert_eq!(
            extract_str(single_extra_spaces).as_deref(),
            Some("Single line")
        );
    }

    #[test]
    fn extract_doc_comments_handles_tabs_and_mixed_whitespace() {
        let tab_in_code: ItemFn = parse_quote! {
            #[doc = " Example:"]
            #[doc = ""]
            #[doc = " \tindented_with_tab"]
            fn tab_in_code() {}
        };
        assert_eq!(
            extract_str(tab_in_code).as_deref(),
            Some("Example:\n\n\tindented_with_tab")
        );

        let all_tabs: ItemFn = parse_quote! {
            #[doc = "\tfirst"]
            #[doc = "\t\tsecond"]
            fn all_tabs() {}
        };
        assert_eq!(extract_str(all_tabs).as_deref(), Some("first\n\tsecond"));

        let mixed: ItemFn = parse_quote! {
            #[doc = "  spaces"]
            #[doc = "\ttab"]
            fn mixed() {}
        };
        assert_eq!(extract_str(mixed).as_deref(), Some("  spaces\n\ttab"));
    }

    #[test]
    fn extract_doc_comments_normalizes_crlf() {
        let crlf: ItemFn = parse_quote! {
            #[doc = "Line 1\r\n\r\n    Indented\r\n"]
            fn crlf() {}
        };
        assert_eq!(extract_str(crlf).as_deref(), Some("Line 1\n\n    Indented"));
    }

    #[test]
    fn extract_doc_comments_ignores_interspersed_attributes() {
        let item: ItemFn = parse_quote! {
            /// First paragraph.
            #[allow(unused)]
            ///
            #[doc(hidden)]
            /// Second paragraph.
            fn interspersed() {}
        };
        assert_eq!(
            extract_str(item).as_deref(),
            Some("First paragraph.\n\nSecond paragraph.")
        );
    }

    #[test]
    fn extract_doc_comments_preserves_macros_and_separating_blank_lines() {
        let standalone: ItemFn = parse_quote! {
            ///
            #[doc = include_str!("doc.md")]
            ///
            fn standalone() {}
        };
        let expr = extract_doc_comments(&standalone.attrs)
            .unwrap()
            .expect("expected macro expr");
        assert_eq!(
            quote! { #expr }.to_string(),
            quote! { include_str!("doc.md") }.to_string()
        );

        let mixed: ItemFn = parse_quote! {
            /// Intro.
            ///
            #[doc = include_str!("body.md")]
            ///
            /// Outro.
            fn mixed() {}
        };
        let expr = extract_doc_comments(&mixed.attrs)
            .unwrap()
            .expect("expected concat expr");
        assert_eq!(
            quote! { #expr }.to_string(),
            quote! { concat!("Intro.\n", "\n", include_str!("body.md"), "\n", "\nOutro.") }
                .to_string()
        );

        let between_macros: ItemFn = parse_quote! {
            #[doc = include_str!("a.md")]
            ///
            #[doc = include_str!("b.md")]
            fn between() {}
        };
        let expr = extract_doc_comments(&between_macros.attrs)
            .unwrap()
            .expect("expected concat expr");
        assert_eq!(
            quote! { #expr }.to_string(),
            quote! { concat!(include_str!("a.md"), "\n", "", "\n", include_str!("b.md")) }
                .to_string()
        );
    }
}
