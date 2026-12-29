use std::{collections::BTreeMap, sync::Arc};

use serde::Serialize;
use serde_json::Value;

use super::{ToolRoute, ToolRouter};
use crate::{
    ErrorData,
    handler::server::tool::ToolCallContext,
    model::{CallToolResponse, CallToolResult, ContentBlock, Extensions, JsonObject},
    service::MaybeSend,
};

#[cfg(not(feature = "local"))]
type DynInject = dyn Fn(&Extensions) -> Option<Value> + Send + Sync;
#[cfg(feature = "local")]
type DynInject = dyn Fn(&Extensions) -> Option<Value>;

#[cfg(not(feature = "local"))]
type DynAuthorize = dyn Fn(&Extensions) -> bool + Send + Sync;
#[cfg(feature = "local")]
type DynAuthorize = dyn Fn(&Extensions) -> bool;

/// A contract put around a tool that is already in a [`ToolRouter`], without
/// changing the tool.
///
/// It is meant for tools that work with private data. The caller, usually a
/// model that has read untrusted text, only sees and sets what the contract
/// names:
///
/// - [`inject`](Self::inject) fills an argument from the request's
///   [`Extensions`] and removes it from the advertised input schema.
/// - [`expose`](Self::expose) names the result fields that leave the server.
///   Every other field is dropped, so a guard without `expose` returns `{}`.
/// - [`authorize`](Self::authorize) refuses the call before the tool runs.
/// - [`closed_input`](Self::closed_input) refuses a tool whose remaining
///   arguments can carry arbitrary text.
///
/// # Results
///
/// The tool has to return a JSON object as structured content, for example
/// through [`Json`](crate::handler::server::wrapper::Json). `expose` selects
/// top-level fields; a nested object is returned whole. Text content and
/// `_meta` are dropped. A result the guard cannot filter (plain text, an input
/// request, a task) and any error of the tool are replaced by a generic error,
/// because their text can quote private values.
///
/// # Example
///
/// ```
/// # #[cfg(feature = "macros")]
/// # mod example {
/// use rmcp::{
///     handler::server::{
///         router::tool::{ToolGuard, ToolGuardError, ToolRouter},
///         wrapper::{Json, Parameters},
///     },
///     schemars, tool, tool_router,
/// };
///
/// /// Put into the request extensions by the authentication layer.
/// #[derive(Clone)]
/// struct Customer(String);
///
/// #[derive(serde::Deserialize, schemars::JsonSchema)]
/// struct InvoiceArgs {
///     customer_id: String,
///     number: u32,
/// }
///
/// #[derive(serde::Serialize, schemars::JsonSchema)]
/// struct Invoice {
///     paid: bool,
///     owner_address: String,
/// }
///
/// struct Billing;
///
/// #[tool_router]
/// impl Billing {
///     #[tool(description = "Look up an invoice")]
///     fn invoice(&self, Parameters(args): Parameters<InvoiceArgs>) -> Json<Invoice> {
///         # let _ = (args.customer_id, args.number);
///         # Json(Invoice { paid: true, owner_address: String::new() })
///     }
/// }
///
/// fn router() -> Result<ToolRouter<Billing>, ToolGuardError> {
///     Billing::tool_router().with_guard(
///         "invoice",
///         ToolGuard::new()
///             .inject("customer_id", |request| {
///                 request.get::<Customer>().map(|customer| customer.0.clone())
///             })
///             .expose(["paid"])
///             .closed_input(),
///     )
/// }
/// # pub fn run() { assert!(router().is_ok()); }
/// # }
/// # #[cfg(feature = "macros")]
/// # example::run();
/// ```
#[derive(Default)]
#[must_use]
pub struct ToolGuard {
    inject: BTreeMap<String, Box<DynInject>>,
    expose: Vec<String>,
    authorize: Vec<Box<DynAuthorize>>,
    closed_input: bool,
}

impl std::fmt::Debug for ToolGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolGuard")
            .field("inject", &self.inject.keys())
            .field("expose", &self.expose)
            .field("authorize", &self.authorize.len())
            .field("closed_input", &self.closed_input)
            .finish()
    }
}

/// Why a [`ToolGuard`] does not fit the tool it was put on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ToolGuardError {
    /// The router has no tool with this name.
    #[error("no tool named `{tool}`")]
    UnknownTool { tool: String },
    /// [`ToolGuard::inject`] names an argument the tool does not declare.
    #[error("tool `{tool}` has no argument `{argument}`")]
    UnknownArgument { tool: String, argument: String },
    /// [`ToolGuard::expose`] names a field the output schema does not declare.
    #[error("tool `{tool}` has no result field `{field}`")]
    UnknownField { tool: String, field: String },
    /// [`ToolGuard::closed_input`] was asked for, but this argument accepts
    /// arbitrary text. The argument is `None` when the schema as a whole does.
    #[error("tool `{tool}` accepts arbitrary text{}", in_argument(.argument))]
    OpenInput {
        tool: String,
        argument: Option<String>,
    },
}

fn in_argument(argument: &Option<String>) -> String {
    match argument {
        Some(argument) => format!(" in argument `{argument}`"),
        None => String::new(),
    }
}

impl ToolGuard {
    /// A guard that exposes nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fill `argument` on the server. The argument disappears from the input
    /// schema, and a call that sets it is refused.
    ///
    /// `value` sees only the request's extensions, never the arguments. When it
    /// returns `None` the call is refused.
    pub fn inject<V, F>(mut self, argument: impl Into<String>, value: F) -> Self
    where
        V: Serialize,
        F: Fn(&Extensions) -> Option<V> + MaybeSend + 'static,
    {
        self.inject.insert(
            argument.into(),
            Box::new(move |request| serde_json::to_value(value(request)?).ok()),
        );
        self
    }

    /// Let these top-level result fields leave the server.
    pub fn expose<N: Into<String>>(mut self, fields: impl IntoIterator<Item = N>) -> Self {
        self.expose.extend(fields.into_iter().map(Into::into));
        self
    }

    /// Refuse the call unless `check` returns `true`. Several checks must all
    /// pass. Like [`inject`](Self::inject), a check sees only the extensions.
    pub fn authorize<F>(mut self, check: F) -> Self
    where
        F: Fn(&Extensions) -> bool + MaybeSend + 'static,
    {
        self.authorize.push(Box::new(check));
        self
    }

    /// Require that the arguments left to the caller are numbers, booleans,
    /// enum values, or arrays and objects of those.
    ///
    /// The input schema decides, so it has to describe what the tool really
    /// accepts. Anything the check does not recognize counts as text. Calls
    /// with an undeclared argument are refused.
    pub fn closed_input(mut self) -> Self {
        self.closed_input = true;
        self
    }

    fn apply<S: MaybeSend + 'static>(
        self,
        mut route: ToolRoute<S>,
    ) -> Result<ToolRoute<S>, ToolGuardError> {
        let tool = || route.attr.name.to_string();

        let mut input = (*route.attr.input_schema).clone();
        if let Some(argument) = self.inject.keys().find(|name| !declares(&input, name)) {
            return Err(ToolGuardError::UnknownArgument {
                tool: tool(),
                argument: argument.clone(),
            });
        }
        retain_properties(&mut input, |name| !self.inject.contains_key(name));
        if self.closed_input {
            check_closed(&input).map_err(|argument| ToolGuardError::OpenInput {
                tool: tool(),
                argument,
            })?;
        }

        if let Some(schema) = &route.attr.output_schema {
            if let Some(field) = self.expose.iter().find(|name| !declares(schema, name)) {
                return Err(ToolGuardError::UnknownField {
                    tool: tool(),
                    field: field.clone(),
                });
            }
            let mut output = (**schema).clone();
            retain_properties(&mut output, |name| self.expose.iter().any(|f| f == name));
            route.attr.output_schema = Some(Arc::new(output));
        }

        let input = Arc::new(input);
        route.attr.input_schema = input.clone();

        // Under `local` the closures are not `Send`, and neither is the route.
        #[cfg_attr(feature = "local", allow(clippy::arc_with_non_send_sync))]
        let guard = Arc::new(self);
        let call = route.call;
        Ok(ToolRoute::new_dyn(
            route.attr,
            move |mut context: ToolCallContext<'_, S>| {
                let (guard, call, input) = (guard.clone(), call.clone(), input.clone());
                Box::pin(async move {
                    context.arguments = Some(guard.admit(&context, &input)?);
                    let tool = context.name.clone();
                    Ok(guard.filter(&tool, call(context).await).into())
                })
            },
        ))
    }

    /// The arguments the tool runs with, or the refusal.
    fn admit<S>(
        &self,
        context: &ToolCallContext<'_, S>,
        input: &JsonObject,
    ) -> Result<JsonObject, ErrorData> {
        let request = &context.request_context.extensions;
        let not_authorized = || ErrorData::invalid_request("not authorized", None);
        if !self.authorize.iter().all(|check| check(request)) {
            return Err(not_authorized());
        }
        let mut arguments = context.arguments.clone().unwrap_or_default();
        if arguments.keys().any(|name| {
            self.inject.contains_key(name) || (self.closed_input && !declares(input, name))
        }) {
            return Err(ErrorData::invalid_params("undeclared argument", None));
        }
        for (name, value) in &self.inject {
            let value = value(request).ok_or_else(not_authorized)?;
            arguments.insert(name.clone(), value);
        }
        Ok(arguments)
    }

    /// The exposed fields of a result, or a generic error.
    fn filter(&self, tool: &str, response: Result<CallToolResponse, ErrorData>) -> CallToolResult {
        if let Ok(CallToolResponse::Complete(CallToolResult {
            structured_content: Some(Value::Object(mut fields)),
            is_error: None | Some(false),
            ..
        })) = response
        {
            fields.retain(|name, _| self.expose.contains(name));
            return CallToolResult::structured(Value::Object(fields));
        }
        // The reason stays out of the log as well: it can quote private values.
        tracing::warn!(tool, "guarded tool failed or returned no structured object");
        CallToolResult::error(vec![ContentBlock::text("the tool failed")])
    }
}

impl<S: MaybeSend + 'static> ToolRouter<S> {
    /// Put a [`ToolGuard`] around the tool named `tool`.
    ///
    /// # Errors
    ///
    /// Fails when the router has no such tool or the guard does not fit its
    /// schemas, so a typo is found when the server starts.
    pub fn with_guard(mut self, tool: &str, guard: ToolGuard) -> Result<Self, ToolGuardError> {
        let route = self
            .map
            .remove(tool)
            .ok_or_else(|| ToolGuardError::UnknownTool {
                tool: tool.to_owned(),
            })?;
        self.add_route(guard.apply(route)?);
        Ok(self)
    }
}

fn properties(schema: &JsonObject) -> Option<&JsonObject> {
    schema.get("properties")?.as_object()
}

fn declares(schema: &JsonObject, name: &str) -> bool {
    properties(schema).is_some_and(|properties| properties.contains_key(name))
}

/// Keep some properties of an object schema, and only the definitions that are
/// still referenced: the others would describe what the guard hides.
fn retain_properties(schema: &mut JsonObject, keep: impl Fn(&str) -> bool) {
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.retain(|name, _| keep(name));
    }
    if let Some(Value::Array(required)) = schema.get_mut("required") {
        required.retain(|name| name.as_str().is_some_and(&keep));
    }
    let Some(Value::Object(mut unused)) = schema.remove("$defs") else {
        return;
    };
    let mut used = JsonObject::new();
    let mut pending = vec![Value::Object(schema.clone())];
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(object) => {
                if let Some(definition) = object.get("$ref").and_then(definition_name)
                    && let Some(schema) = unused.remove(definition)
                {
                    pending.push(schema.clone());
                    used.insert(definition.to_owned(), schema);
                }
                pending.extend(object.into_iter().map(|(_, value)| value));
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    if !used.is_empty() {
        schema.insert("$defs".to_owned(), Value::Object(used));
    }
}

fn definition_name(reference: &Value) -> Option<&str> {
    reference.as_str()?.strip_prefix("#/$defs/")
}

/// Keywords that can admit values the checks below do not look at.
const UNCHECKED: [&str; 6] = [
    "allOf",
    "not",
    "if",
    "patternProperties",
    "unevaluatedProperties",
    "prefixItems",
];

/// `Err` holds the argument that accepts arbitrary text, or `None` for the
/// schema itself.
fn check_closed(schema: &JsonObject) -> Result<(), Option<String>> {
    let open_root = UNCHECKED
        .iter()
        .chain(&["oneOf", "anyOf", "$ref"])
        .any(|keyword| schema.contains_key(*keyword))
        || !closes_additional_properties(schema);
    if open_root {
        return Err(None);
    }
    let definitions = schema.get("$defs");
    match properties(schema)
        .into_iter()
        .flatten()
        .find(|(_, schema)| !is_closed(schema, definitions, 0))
    {
        Some((name, _)) => Err(Some(name.clone())),
        None => Ok(()),
    }
}

/// An absent keyword is fine: a derived `Deserialize` ignores such fields.
fn closes_additional_properties(schema: &JsonObject) -> bool {
    matches!(
        schema.get("additionalProperties"),
        None | Some(Value::Bool(false))
    )
}

fn is_closed(schema: &Value, definitions: Option<&Value>, depth: u8) -> bool {
    // A recursive type ends here and counts as open.
    let Some(schema) = schema.as_object().filter(|_| depth < 16) else {
        return false;
    };
    let closed = |schema: &Value| is_closed(schema, definitions, depth + 1);
    if schema.contains_key("enum") || schema.contains_key("const") {
        return true;
    }
    if UNCHECKED
        .iter()
        .any(|keyword| schema.contains_key(*keyword))
    {
        return false;
    }
    if !properties(schema).is_none_or(|properties| properties.values().all(closed)) {
        return false;
    }
    if let Some(reference) = schema.get("$ref") {
        return definition_name(reference)
            .and_then(|name| definitions?.get(name))
            .is_some_and(closed);
    }
    if let Some(variants) = schema.get("oneOf").or_else(|| schema.get("anyOf")) {
        return variants
            .as_array()
            .is_some_and(|variants| !variants.is_empty() && variants.iter().all(closed));
    }
    let kinds = match schema.get("type") {
        Some(Value::Array(kinds)) => kinds.iter().collect(),
        Some(kind) => vec![kind],
        None => return false,
    };
    !kinds.is_empty()
        && kinds.iter().all(|kind| match kind.as_str() {
            Some("integer" | "number" | "boolean" | "null") => true,
            Some("array") => schema.get("items").is_some_and(closed),
            Some("object") => {
                schema.contains_key("properties") && closes_additional_properties(schema)
            }
            _ => false,
        })
}
