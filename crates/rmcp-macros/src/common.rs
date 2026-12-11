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

/// Extract documentation from doc attributes
pub fn extract_doc_line(
    existing_docs: Option<Expr>,
    attr: &Attribute,
) -> syn::Result<Option<Expr>> {
    if !attr.path().is_ident("doc") {
        return Ok(existing_docs);
    }

    let syn::Meta::NameValue(name_value) = &attr.meta else {
        return Ok(existing_docs);
    };

    let value = &name_value.value;
    let this_expr: Option<Expr> = match value {
        // Preserve macros such as `include_str!(...)`
        syn::Expr::Macro(_) => Some(value.clone()),
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(lit_str),
            ..
        }) => {
            let content = lit_str.value().trim().to_string();
            if content.is_empty() {
                return Ok(existing_docs);
            }
            Some(Expr::Lit(syn::ExprLit {
                attrs: Vec::new(),
                lit: syn::Lit::Str(syn::LitStr::new(&content, lit_str.span())),
            }))
        }
        _ => return Ok(existing_docs),
    };

    match (existing_docs, this_expr) {
        (Some(existing), Some(this)) => {
            syn::parse2::<Expr>(quote! { concat!(#existing, "\n", #this) }).map(Some)
        }
        (Some(existing), None) => Ok(Some(existing)),
        (None, Some(this)) => Ok(Some(this)),
        _ => Ok(None),
    }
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
