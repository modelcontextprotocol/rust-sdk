//! Prompt handling infrastructure for MCP servers
//!
//! This module provides the core types and traits for implementing prompt handlers
//! in MCP servers. Prompts allow servers to provide reusable templates for LLM
//! interactions with customizable arguments.

use std::{future::Future, marker::PhantomData};

#[cfg(not(feature = "local"))]
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;

use super::common::{AsRequestContext, FromContextPart};
pub use super::{
    common::{Extension, RequestId},
    tool::{InputResponses, RequestState},
};
use crate::{
    RoleServer,
    handler::server::wrapper::Parameters,
    model::{
        GetPromptRequestParams, GetPromptResponse, GetPromptResult, InputRequiredResult,
        PromptMessage,
    },
    service::{MaybeBoxFuture, MaybeSend, MaybeSendFuture, RequestContext},
};

/// Context for prompt retrieval operations
#[non_exhaustive]
pub struct PromptContext<'a, S> {
    /// The server handling this prompt request.
    pub server: &'a S,
    /// The name of the prompt being requested.
    pub name: String,
    /// The arguments supplied for the prompt.
    pub arguments: Option<serde_json::Map<String, serde_json::Value>>,
    /// The request-specific context for this prompt request.
    pub context: RequestContext<RoleServer>,
    /// Client responses to input requests from the previous MRTR round.
    pub input_responses: Option<crate::model::InputResponses>,
    /// Opaque state returned by the server during the previous MRTR round.
    pub request_state: Option<String>,
}

impl<'a, S> PromptContext<'a, S> {
    /// Creates a context from a prompt name and its arguments, without the MRTR
    /// retry fields. Use [`PromptContext::from_request`] to keep them.
    pub fn new(
        server: &'a S,
        name: String,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        context: RequestContext<RoleServer>,
    ) -> Self {
        Self {
            server,
            name,
            arguments,
            context,
            input_responses: None,
            request_state: None,
        }
    }

    /// Creates a context from a whole `prompts/get` request, keeping the MRTR
    /// retry fields.
    pub fn from_request(
        server: &'a S,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Self {
        // No `..` here: a field added to the request later has to be handled, not dropped.
        let GetPromptRequestParams {
            meta: _,
            name,
            arguments,
            input_responses,
            request_state,
        } = request;
        Self {
            server,
            name,
            arguments,
            context,
            input_responses,
            request_state,
        }
    }
}

impl<S> AsRequestContext for PromptContext<'_, S> {
    fn as_request_context(&self) -> &RequestContext<RoleServer> {
        &self.context
    }

    fn as_request_context_mut(&mut self) -> &mut RequestContext<RoleServer> {
        &mut self.context
    }
}

/// Trait for handling prompt retrieval
pub trait GetPromptHandler<S, A> {
    fn handle(
        self,
        context: PromptContext<'_, S>,
    ) -> MaybeBoxFuture<'_, Result<GetPromptResponse, crate::ErrorData>>;
}

/// Type alias for dynamic prompt handlers
#[cfg(not(feature = "local"))]
pub type DynGetPromptHandler<S> = dyn for<'a> Fn(PromptContext<'a, S>) -> BoxFuture<'a, Result<GetPromptResponse, crate::ErrorData>>
    + Send
    + Sync;

#[cfg(feature = "local")]
pub type DynGetPromptHandler<S> = dyn for<'a> Fn(
    PromptContext<'a, S>,
) -> futures::future::LocalBoxFuture<
    'a,
    Result<GetPromptResponse, crate::ErrorData>,
>;

/// Adapter type for async methods that return `Vec<PromptMessage>`
pub struct AsyncMethodAdapter<T>(PhantomData<T>);

/// Adapter type for async methods with parameters that return `Vec<PromptMessage>`
pub struct AsyncMethodWithArgsAdapter<T>(PhantomData<T>);

/// Adapter types for macro-generated implementations
#[allow(clippy::type_complexity)]
pub struct AsyncPromptAdapter<P, Fut, R>(PhantomData<fn(P) -> fn(Fut) -> R>);
pub struct SyncPromptAdapter<P, R>(PhantomData<fn(P) -> R>);
pub struct AsyncPromptMethodAdapter<P, R>(PhantomData<fn(P) -> R>);
pub struct SyncPromptMethodAdapter<P, R>(PhantomData<fn(P) -> R>);

/// Trait for types that can be converted into GetPromptResult
pub trait IntoGetPromptResult {
    fn into_get_prompt_result(self) -> Result<GetPromptResponse, crate::ErrorData>;
}

impl IntoGetPromptResult for GetPromptResult {
    fn into_get_prompt_result(self) -> Result<GetPromptResponse, crate::ErrorData> {
        Ok(self.into())
    }
}

impl IntoGetPromptResult for InputRequiredResult {
    fn into_get_prompt_result(self) -> Result<GetPromptResponse, crate::ErrorData> {
        Ok(self.into())
    }
}

impl IntoGetPromptResult for GetPromptResponse {
    fn into_get_prompt_result(self) -> Result<GetPromptResponse, crate::ErrorData> {
        Ok(self)
    }
}

impl IntoGetPromptResult for Vec<PromptMessage> {
    fn into_get_prompt_result(self) -> Result<GetPromptResponse, crate::ErrorData> {
        Ok(GetPromptResult::new(self).into())
    }
}

impl<T: IntoGetPromptResult> IntoGetPromptResult for Result<T, crate::ErrorData> {
    fn into_get_prompt_result(self) -> Result<GetPromptResponse, crate::ErrorData> {
        self.and_then(|v| v.into_get_prompt_result())
    }
}

// Future wrapper that automatically handles IntoGetPromptResult conversion
pin_project_lite::pin_project! {
    #[project = IntoGetPromptResultFutProj]
    #[non_exhaustive]
    pub enum IntoGetPromptResultFut<F, R> {
        Pending {
            #[pin]
            fut: F,
            _marker: PhantomData<R>,
        },
        Ready {
            #[pin]
            result: futures::future::Ready<Result<GetPromptResponse, crate::ErrorData>>,
        }
    }
}

impl<F, R> Future for IntoGetPromptResultFut<F, R>
where
    F: Future<Output = R>,
    R: IntoGetPromptResult,
{
    type Output = Result<GetPromptResponse, crate::ErrorData>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        match self.project() {
            IntoGetPromptResultFutProj::Pending { fut, _marker } => fut
                .poll(cx)
                .map(IntoGetPromptResult::into_get_prompt_result),
            IntoGetPromptResultFutProj::Ready { result } => result.poll(cx),
        }
    }
}

// Prompt-specific extractor for prompt name
#[expect(clippy::exhaustive_structs, reason = "intentionally exhaustive")]
pub struct PromptName(pub String);

impl<S> FromContextPart<PromptContext<'_, S>> for PromptName {
    fn from_context_part(context: &mut PromptContext<S>) -> Result<Self, crate::ErrorData> {
        Ok(Self(context.name.clone()))
    }
}

// MRTR extractors, shared with tool handlers
impl<S> FromContextPart<PromptContext<'_, S>> for RequestState {
    fn from_context_part(context: &mut PromptContext<S>) -> Result<Self, crate::ErrorData> {
        Ok(Self(context.request_state.take()))
    }
}

impl<S> FromContextPart<PromptContext<'_, S>> for InputResponses {
    fn from_context_part(context: &mut PromptContext<S>) -> Result<Self, crate::ErrorData> {
        Ok(Self(context.input_responses.take()))
    }
}

// Special implementation for Parameters that handles prompt arguments
impl<S, P> FromContextPart<PromptContext<'_, S>> for Parameters<P>
where
    P: DeserializeOwned,
{
    fn from_context_part(context: &mut PromptContext<S>) -> Result<Self, crate::ErrorData> {
        let params = if let Some(args_map) = context.arguments.take() {
            let args_value = serde_json::Value::Object(args_map);
            serde_json::from_value::<P>(args_value).map_err(|e| {
                crate::ErrorData::invalid_params(format!("Failed to parse parameters: {}", e), None)
            })?
        } else {
            // Try to deserialize from empty object for optional fields
            serde_json::from_value::<P>(serde_json::json!({})).map_err(|e| {
                crate::ErrorData::invalid_params(
                    format!("Missing required parameters: {}", e),
                    None,
                )
            })?
        };
        Ok(Parameters(params))
    }
}

// Macro to generate GetPromptHandler implementations for various parameter combinations
macro_rules! impl_prompt_handler_for {
    ($($T: ident)*) => {
        impl_prompt_handler_for!([] [$($T)*]);
    };
    // finished
    ([$($Tn: ident)*] []) => {
        impl_prompt_handler_for!(@impl $($Tn)*);
    };
    ([$($Tn: ident)*] [$Tn_1: ident $($Rest: ident)*]) => {
        impl_prompt_handler_for!(@impl $($Tn)*);
        impl_prompt_handler_for!([$($Tn)* $Tn_1] [$($Rest)*]);
    };
    (@impl $($Tn: ident)*) => {
        // Implementation for async methods (transformed by #[prompt] macro)
        impl<$($Tn,)* S, F, R> GetPromptHandler<S, ($($Tn,)*)> for F
        where
            $(
                $Tn: for<'a> FromContextPart<PromptContext<'a, S>> + MaybeSendFuture,
            )*
            F: FnOnce(&S, $($Tn,)*) -> MaybeBoxFuture<'_, R> + MaybeSendFuture,
            R: IntoGetPromptResult + MaybeSendFuture + 'static,
            S: MaybeSend + 'static,
        {
            #[allow(unused_variables, non_snake_case, unused_mut)]
            fn handle(
                self,
                mut context: PromptContext<'_, S>,
            ) -> MaybeBoxFuture<'_, Result<GetPromptResponse, crate::ErrorData>>
            {
                $(
                    let result = $Tn::from_context_part(&mut context);
                    let $Tn = match result {
                        Ok(value) => value,
                        Err(e) => return Box::pin(std::future::ready(Err(e))),
                    };
                )*
                let service = context.server;
                let fut = self(service, $($Tn,)*);
                Box::pin(async move {
                    let result = fut.await;
                    result.into_get_prompt_result()
                })
            }
        }


        // Implementation for sync methods
        impl<$($Tn,)* S, F, R> GetPromptHandler<S, SyncPromptMethodAdapter<($($Tn,)*), R>> for F
        where
            $(
                $Tn: for<'a> FromContextPart<PromptContext<'a, S>> + MaybeSendFuture,
            )*
            F: FnOnce(&S, $($Tn,)*) -> R + MaybeSendFuture,
            R: IntoGetPromptResult + MaybeSendFuture,
            S: MaybeSend,
        {
            #[allow(unused_variables, non_snake_case, unused_mut)]
            fn handle(
                self,
                mut context: PromptContext<'_, S>,
            ) -> MaybeBoxFuture<'_, Result<GetPromptResponse, crate::ErrorData>>
            {
                $(
                    let result = $Tn::from_context_part(&mut context);
                    let $Tn = match result {
                        Ok(value) => value,
                        Err(e) => return Box::pin(std::future::ready(Err(e))),
                    };
                )*
                let service = context.server;
                let result = self(service, $($Tn,)*);
                Box::pin(std::future::ready(result.into_get_prompt_result()))
            }
        }


        // AsyncPromptAdapter - for standalone functions returning GetPromptResult
        impl<$($Tn,)* S, F, Fut, R> GetPromptHandler<S, AsyncPromptAdapter<($($Tn,)*), Fut, R>> for F
        where
            $(
                $Tn: for<'a> FromContextPart<PromptContext<'a, S>> + MaybeSendFuture + 'static,
            )*
            F: FnOnce($($Tn,)*) -> Fut + MaybeSendFuture + 'static,
            Fut: Future<Output = Result<R, crate::ErrorData>> + MaybeSendFuture + 'static,
            R: IntoGetPromptResult + MaybeSendFuture + 'static,
            S: MaybeSend + 'static,
        {
            #[allow(unused_variables, non_snake_case, unused_mut)]
            fn handle(
                self,
                mut context: PromptContext<'_, S>,
            ) -> MaybeBoxFuture<'_, Result<GetPromptResponse, crate::ErrorData>>
            {
                // Extract all parameters before moving into the async block
                $(
                    let result = $Tn::from_context_part(&mut context);
                    let $Tn = match result {
                        Ok(value) => value,
                        Err(e) => return Box::pin(std::future::ready(Err(e))),
                    };
                )*

                // Since we're dealing with standalone functions that don't take &S,
                // we can return a 'static future
                Box::pin(async move {
                    let result = self($($Tn,)*).await?;
                    result.into_get_prompt_result()
                })
            }
        }


        // SyncPromptAdapter - for standalone sync functions returning Result
        impl<$($Tn,)* S, F, R> GetPromptHandler<S, SyncPromptAdapter<($($Tn,)*), R>> for F
        where
            $(
                $Tn: for<'a> FromContextPart<PromptContext<'a, S>> + MaybeSendFuture + 'static,
            )*
            F: FnOnce($($Tn,)*) -> Result<R, crate::ErrorData> + MaybeSendFuture + 'static,
            R: IntoGetPromptResult + MaybeSendFuture + 'static,
            S: MaybeSend,
        {
            #[allow(unused_variables, non_snake_case, unused_mut)]
            fn handle(
                self,
                mut context: PromptContext<'_, S>,
            ) -> MaybeBoxFuture<'_, Result<GetPromptResponse, crate::ErrorData>>
            {
                $(
                    let result = $Tn::from_context_part(&mut context);
                    let $Tn = match result {
                        Ok(value) => value,
                        Err(e) => return Box::pin(std::future::ready(Err(e))),
                    };
                )*
                let result = self($($Tn,)*);
                Box::pin(std::future::ready(result.and_then(|r| r.into_get_prompt_result())))
            }
        }

    };
}

// Invoke the macro to generate implementations for up to 16 parameters
impl_prompt_handler_for!(T0 T1 T2 T3 T4 T5 T6 T7 T8 T9 T10 T11 T12 T13 T14 T15);

/// Extract prompt arguments from a type's JSON schema
/// This function analyzes the schema of a type and extracts the properties
/// as PromptArgument entries with name, description, and required status.
///
/// Argument order follows the schema `properties` map, which is sorted by name
/// unless `serde_json`'s `preserve_order` feature is enabled.
pub fn cached_arguments_from_schema<T: schemars::JsonSchema + std::any::Any>()
-> Option<Vec<crate::model::PromptArgument>> {
    let schema = super::common::schema_for_type::<T>();
    let schema_value = serde_json::Value::Object((*schema).clone());

    let properties = schema_value.get("properties").and_then(|p| p.as_object());

    if let Some(props) = properties {
        let required = schema_value
            .get("required")
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .collect::<std::collections::HashSet<_>>()
            })
            .unwrap_or_default();

        let mut arguments = Vec::new();
        for (name, prop_schema) in props {
            let description = prop_schema
                .get("description")
                .and_then(|d| d.as_str())
                .map(|s| s.to_string());

            arguments.push(crate::model::PromptArgument {
                name: name.clone(),
                title: None,
                description,
                required: Some(required.contains(name.as_str())),
            });
        }

        if arguments.is_empty() {
            None
        } else {
            Some(arguments)
        }
    } else {
        None
    }
}

/// Extract prompt arguments from a type's JSON schema in field declaration order.
///
/// This is the same as [`cached_arguments_from_schema`], then reordered to match
/// the field names `T`'s [`DeserializeOwned`] implementation reports. Serde
/// renames are applied. Names that are not declared fields, such as properties
/// introduced by `#[serde(flatten)]`, keep their relative schema order and
/// follow the declared fields.
#[doc(hidden)]
pub fn cached_arguments_from_schema_ordered<
    T: schemars::JsonSchema + DeserializeOwned + std::any::Any,
>() -> Option<Vec<crate::model::PromptArgument>> {
    cached_arguments_from_schema::<T>().map(sort_arguments_by_declared_fields::<T>)
}

/// Reorders prompt arguments to match the order in which `T` declares its fields.
fn sort_arguments_by_declared_fields<T: DeserializeOwned>(
    mut arguments: Vec<crate::model::PromptArgument>,
) -> Vec<crate::model::PromptArgument> {
    if let Some(fields) = declared_struct_fields::<T>() {
        arguments.sort_by_key(|argument| {
            fields
                .iter()
                .position(|field| *field == argument.name)
                .unwrap_or(usize::MAX)
        });
    }
    arguments
}

/// The field names `T` passes to [`serde::Deserializer::deserialize_struct`], if any.
///
/// Structs that deserialize through a map, including those with `#[serde(flatten)]`,
/// do not report a field list.
///
/// `panic = "abort"` builds skip the probe: `catch_unwind` cannot recover a
/// panicking `Deserialize` impl, so schema order is kept instead.
fn declared_struct_fields<T: DeserializeOwned>() -> Option<&'static [&'static str]> {
    #[cfg(not(panic = "unwind"))]
    {
        let _ = std::marker::PhantomData::<T>;
        None
    }

    #[cfg(panic = "unwind")]
    {
        use serde::de::{Deserializer, Error as _, Visitor, value::Error};

        struct FieldProbe<'a>(&'a mut Option<&'static [&'static str]>);

        impl<'de> Deserializer<'de> for FieldProbe<'_> {
            type Error = Error;

            fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Error> {
                Err(Error::custom("not a struct"))
            }

            fn deserialize_struct<V: Visitor<'de>>(
                self,
                _name: &'static str,
                fields: &'static [&'static str],
                _visitor: V,
            ) -> Result<V::Value, Error> {
                *self.0 = Some(fields);
                Err(Error::custom("field probe"))
            }

            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map enum identifier ignored_any
            }
        }

        let mut fields = None;
        // User `Deserialize` impls may panic on the probe error (for example by
        // unwrapping). Treat that like a missing field list and keep schema order.
        let probe = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = T::deserialize(FieldProbe(&mut fields));
        }));
        if probe.is_err() {
            return None;
        }
        fields
    }
}

#[cfg(test)]
mod tests {
    use schemars::JsonSchema;
    use serde::Deserialize;

    use super::*;
    use crate::handler::server::wrapper::Parameters;

    fn argument_names(arguments: Option<Vec<crate::model::PromptArgument>>) -> Vec<String> {
        arguments
            .unwrap_or_default()
            .into_iter()
            .map(|argument| argument.name)
            .collect()
    }

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct SchemaOnlyArgs {
        text: String,
        target_language: String,
        source_language: Option<String>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct TranslateArgs {
        /// Text to translate
        text: String,
        /// Target language
        target_language: String,
        /// Optional source language
        source_language: Option<String>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[serde(rename_all = "camelCase")]
    #[allow(dead_code)]
    struct RenamedArgs {
        zip_code: String,
        #[serde(rename = "aaa")]
        house_number: Option<String>,
        country: String,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct ExtraFields {
        zebra: String,
        apple: String,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct FlattenArgs {
        first: String,
        #[serde(flatten)]
        extra: ExtraFields,
        last: Option<String>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct EmptyArgs {}

    #[derive(JsonSchema)]
    #[allow(dead_code)]
    struct PanickingArgs {
        zebra: String,
        apple: String,
    }

    impl<'de> Deserialize<'de> for PanickingArgs {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            // FieldProbe is not real input, so this fails; unwrap turns the
            // error into a panic that must not abort argument listing.
            let _ = String::deserialize(deserializer).unwrap();
            unreachable!()
        }
    }

    #[test]
    fn cached_arguments_from_schema_keeps_schema_property_order() {
        // The public helper stays callable with only JsonSchema, and still
        // reflects the schema map order rather than adding a Deserialize bound.
        assert_eq!(
            argument_names(cached_arguments_from_schema::<SchemaOnlyArgs>()),
            ["source_language", "target_language", "text"]
        );
    }

    #[test]
    fn ordered_arguments_follow_declaration_order_and_serde_renames() {
        assert_eq!(
            argument_names(cached_arguments_from_schema_ordered::<TranslateArgs>()),
            ["text", "target_language", "source_language"]
        );
        assert_eq!(
            argument_names(cached_arguments_from_schema_ordered::<
                Parameters<TranslateArgs>,
            >()),
            ["text", "target_language", "source_language"]
        );
        assert_eq!(
            argument_names(cached_arguments_from_schema_ordered::<RenamedArgs>()),
            ["zipCode", "aaa", "country"]
        );
    }

    #[test]
    fn ordered_arguments_keep_required_flags_and_descriptions() {
        let arguments = cached_arguments_from_schema_ordered::<TranslateArgs>().unwrap();
        assert_eq!(
            arguments
                .iter()
                .map(|argument| (
                    argument.name.as_str(),
                    argument.required,
                    argument.description.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                ("text", Some(true), Some("Text to translate")),
                ("target_language", Some(true), Some("Target language")),
                (
                    "source_language",
                    Some(false),
                    Some("Optional source language")
                ),
            ]
        );
    }

    #[test]
    fn ordered_arguments_fall_back_for_flatten_empty_and_non_struct() {
        let flattened = argument_names(cached_arguments_from_schema_ordered::<FlattenArgs>());
        assert_eq!(flattened.len(), 4);
        assert!(flattened.contains(&"first".to_string()));
        assert!(flattened.contains(&"last".to_string()));
        assert!(flattened.contains(&"apple".to_string()));
        assert!(flattened.contains(&"zebra".to_string()));
        // Flattened structs deserialize as a map, so declaration order is unknown
        // and the schema property order is preserved.
        assert_eq!(
            flattened,
            argument_names(cached_arguments_from_schema::<FlattenArgs>())
        );

        assert_eq!(cached_arguments_from_schema_ordered::<EmptyArgs>(), None);
        assert_eq!(cached_arguments_from_schema_ordered::<String>(), None);
        assert_eq!(cached_arguments_from_schema::<String>(), None);
    }

    #[test]
    fn ordered_arguments_keep_schema_order_when_deserialize_panics() {
        // A custom Deserialize impl that unwraps on the probe error panics.
        // Listing must still succeed and keep the schema property order.
        assert_eq!(
            argument_names(cached_arguments_from_schema_ordered::<PanickingArgs>()),
            ["apple", "zebra"]
        );
        assert_eq!(
            argument_names(cached_arguments_from_schema_ordered::<
                Parameters<PanickingArgs>,
            >()),
            ["apple", "zebra"]
        );
        assert_eq!(
            argument_names(cached_arguments_from_schema_ordered::<PanickingArgs>()),
            argument_names(cached_arguments_from_schema::<PanickingArgs>())
        );
    }
}
