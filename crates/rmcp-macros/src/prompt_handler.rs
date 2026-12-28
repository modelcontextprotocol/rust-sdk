use darling::FromMeta;
use proc_macro2::TokenStream;
use quote::quote;
use syn::{Expr, ImplItem, ItemImpl, parse_quote};

use crate::{
    common::{has_method, has_sibling_handler},
    tool_handler::{CallerCapability, build_get_info},
};

#[derive(FromMeta, Debug, Default)]
#[darling(default)]
pub struct PromptHandlerAttribute {
    pub router: Option<Expr>,
    pub meta: Option<Expr>,
}

pub fn prompt_handler(attr: TokenStream, input: TokenStream) -> syn::Result<TokenStream> {
    let mut impl_block = syn::parse2::<ItemImpl>(input)?;

    // `#[tool_handler]` generates `get_info` for both macros and detects this one by its
    // attribute, which is gone once expanded. Move below it so it always expands first.
    if has_sibling_handler(&impl_block, "tool_handler") {
        impl_block
            .attrs
            .push(parse_quote! { #[rmcp::prompt_handler(#attr)] });
        return Ok(quote! { #impl_block });
    }

    let attribute = if attr.is_empty() {
        Default::default()
    } else {
        let attr_args = darling::ast::NestedMeta::parse_meta_list(attr)?;
        PromptHandlerAttribute::from_list(&attr_args)?
    };

    let router_expr = attribute
        .router
        .unwrap_or_else(|| syn::parse2(quote! { Self::prompt_router() }).unwrap());

    // Add get_prompt implementation
    let get_prompt_impl: ImplItem = parse_quote! {
        async fn get_prompt(
            &self,
            request: rmcp::model::GetPromptRequestParams,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> Result<rmcp::model::GetPromptResponse, rmcp::ErrorData> {
            let prompt_context = rmcp::handler::server::prompt::PromptContext::from_request(
                self,
                request,
                context,
            );
            #router_expr.get_prompt(prompt_context).await
        }
    };

    let meta = if let Some(meta) = attribute.meta {
        quote! { Some(#meta) }
    } else {
        quote! { None }
    };

    // Add list_prompts implementation
    let list_prompts_impl: ImplItem = parse_quote! {
        async fn list_prompts(
            &self,
            request: Option<rmcp::model::PaginatedRequestParams>,
            context: rmcp::service::RequestContext<rmcp::RoleServer>,
        ) -> Result<rmcp::model::ListPromptsResult, rmcp::ErrorData> {
                rmcp::handler::server::common::reject_cursor(request.as_ref())?;
            let prompts = #router_expr.list_all();
            let supports_cache_hints = context.protocol_version().is_some_and(|version| {
                version >= rmcp::model::ProtocolVersion::V_2026_07_28
            });
            Ok(rmcp::model::ListPromptsResult {
                result_type: Some(rmcp::model::ResultType::COMPLETE),
                prompts,
                meta: #meta,
                next_cursor: None,
                ttl_ms: supports_cache_hints.then_some(0),
                cache_scope: supports_cache_hints
                    .then_some(rmcp::model::CacheScope::Public),
            })
        }
    };

    if !has_method("get_prompt", &impl_block) {
        impl_block.items.push(get_prompt_impl);
    }
    if !has_method("list_prompts", &impl_block) {
        impl_block.items.push(list_prompts_impl);
    }

    // Auto-generate get_info() if not already provided
    if !has_method("get_info", &impl_block) {
        let get_info_fn = build_get_info(&impl_block, None, None, None, CallerCapability::Prompts)?;
        impl_block.items.push(get_info_fn);
    }

    Ok(quote! {
        #impl_block
    })
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_prompt_handler_macro() -> syn::Result<()> {
        let input = quote! {
            impl ServerHandler for MyPromptHandler {
                // Other handler methods...
            }
        };

        let result = prompt_handler(TokenStream::new(), input)?;
        let result_str = result.to_string();

        // Check that the required methods were generated
        assert!(result_str.contains("async fn get_prompt"));
        // The whole request goes into the context, so the MRTR retry fields reach the handler.
        assert!(result_str.contains("from_request"), "{result_str}");
        assert!(result_str.contains("async fn list_prompts"));
        assert!(result_str.contains("ListPromptsResult"));

        Ok(())
    }

    #[test]
    fn test_prompt_handler_keeps_hand_written_methods() -> syn::Result<()> {
        let input = quote! {
            impl ServerHandler for MyPromptHandler {
                async fn list_prompts(
                    &self,
                    request: Option<PaginatedRequestParams>,
                    context: RequestContext<RoleServer>,
                ) -> Result<ListPromptsResult, ErrorData> {
                    hand_written_list_prompts()
                }
            }
        };

        let result_str = prompt_handler(TokenStream::new(), input)?.to_string();

        assert!(
            result_str.contains("hand_written_list_prompts"),
            "{result_str}"
        );
        assert_eq!(
            result_str.matches("fn list_prompts").count(),
            1,
            "{result_str}"
        );
        assert!(result_str.contains("async fn get_prompt"), "{result_str}");

        Ok(())
    }

    #[test]
    fn test_prompt_handler_with_custom_router() -> syn::Result<()> {
        let attr = quote! { router = self.get_prompt_router() };
        let input = quote! {
            impl ServerHandler for MyPromptHandler {
                // Other handler methods...
            }
        };

        let result = prompt_handler(attr, input)?;
        let result_str = result.to_string();

        // Check that the custom router expression is used
        assert!(
            result_str.contains("self")
                && result_str.contains("get_prompt_router")
                && result_str.contains("get_prompt")
        );
        assert!(
            result_str.contains("self")
                && result_str.contains("get_prompt_router")
                && result_str.contains("list_all")
        );

        Ok(())
    }
}
