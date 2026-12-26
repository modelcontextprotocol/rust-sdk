//! Thin adapters for the SDK's two directional message enums.
use super::*;
use crate::model::*;

#[doc(hidden)]
pub trait Message {
    fn name(&self) -> &str;
    fn into_params(self) -> Option<Value>;
    fn custom(&self) -> bool;
}

macro_rules! message {
    ($ty:ident, $variant:ident) => {
        impl Message for $ty {
            fn name(&self) -> &str {
                self.method()
            }
            fn into_params(self) -> Option<Value> {
                if let Self::$variant(custom) = self {
                    custom.params
                } else {
                    None
                }
            }
            fn custom(&self) -> bool {
                matches!(self, Self::$variant(_))
            }
        }
    };
}
message!(ClientRequest, CustomRequest);
message!(ServerRequest, CustomRequest);
message!(ClientNotification, CustomNotification);
message!(ServerNotification, CustomNotification);

/// SDK roles supported by the checked extension path.
pub trait Role:
    ServiceRole<
        Req: Message,
        Not: Message,
        PeerReq: Message,
        PeerNot: Message,
        Resp: From<CustomResult> + Reply,
        PeerResp: Reply,
    >
{
    type Capabilities: Clone;
    #[doc(hidden)]
    fn caps(info: &mut Self::Info) -> &mut Self::Capabilities;
    #[doc(hidden)]
    fn entries(caps: &mut Self::Capabilities) -> &mut Option<ExtensionCapabilities>;
    #[doc(hidden)]
    fn normalize_outbound(_request: &mut Self::Req) {}
    #[doc(hidden)]
    fn advertise(_reply: &mut Self::Resp, _entries: &ExtensionCapabilities) {}
    /// Shape what the outermost layer returns for the negotiated version.
    #[doc(hidden)]
    fn shape(
        reply: Result<Self::Resp, ErrorData>,
        _ctx: &RequestContext<Self>,
    ) -> Result<Self::Resp, ErrorData> {
        reply
    }
    #[doc(hidden)]
    fn validate<S: Service<Self>>(
        _service: &S,
        _request: &Self::PeerReq,
        _ctx: &RequestContext<Self>,
    ) -> Result<(), ErrorData> {
        Ok(())
    }
}

#[cfg(feature = "client")]
impl Role for crate::RoleClient {
    type Capabilities = ClientCapabilities;
    fn normalize_outbound(request: &mut Self::Req) {
        // Mirror the serializer's precedence, but move the typed parameters'
        // metadata so a layer removing an entry cannot expose a stale copy.
        let typed = match request {
            ClientRequest::CallToolRequest(r) => r.params.meta.take(),
            ClientRequest::GetPromptRequest(r) => r.params.meta.take(),
            ClientRequest::ReadResourceRequest(r) => r.params.meta.take(),
            _ => None,
        };
        if let Some(mut meta) = typed {
            let runtime = request.get_meta_mut();
            meta.extend(std::mem::take(runtime));
            *runtime = meta;
        }
    }
    fn caps(info: &mut Self::Info) -> &mut Self::Capabilities {
        &mut info.capabilities
    }
    fn entries(caps: &mut Self::Capabilities) -> &mut Option<ExtensionCapabilities> {
        &mut caps.extensions
    }
}

#[cfg(feature = "server")]
impl Role for crate::RoleServer {
    type Capabilities = ServerCapabilities;
    fn caps(info: &mut Self::Info) -> &mut Self::Capabilities {
        &mut info.capabilities
    }
    fn entries(caps: &mut Self::Capabilities) -> &mut Option<ExtensionCapabilities> {
        &mut caps.extensions
    }
    fn advertise(reply: &mut Self::Resp, entries: &ExtensionCapabilities) {
        let caps = match reply {
            ServerResult::DiscoverResult(result) => &mut result.capabilities,
            ServerResult::InitializeResult(result) => &mut result.capabilities,
            _ => return,
        };
        if !entries.is_empty() {
            caps.extensions
                .get_or_insert_default()
                .extend(entries.clone());
        }
    }
    fn shape(
        reply: Result<Self::Resp, ErrorData>,
        ctx: &RequestContext<Self>,
    ) -> Result<Self::Resp, ErrorData> {
        crate::handler::server::shape_result_for_protocol_version(
            reply,
            ctx.protocol_version().as_ref(),
        )
    }
    fn validate<S: Service<Self>>(
        service: &S,
        request: &Self::PeerReq,
        ctx: &RequestContext<Self>,
    ) -> Result<(), ErrorData> {
        if !matches!(request, ClientRequest::InitializeRequest(_)) {
            crate::handler::server::validate_request_meta(
                service,
                ctx,
                matches!(request, ClientRequest::DiscoverRequest(_)),
            )?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Validator(pub fn(&Value) -> bool);
impl Validator {
    pub fn of<T: DeserializeOwned>() -> Self {
        Self(|value| value.is_object() && T::deserialize(value).is_ok())
    }
}

/// Match typed results against the original request, including alternative
/// results emitted during multi-round exchanges.
#[doc(hidden)]
pub trait Reply {
    fn opaque_input(&self) -> Option<&Value> {
        None
    }
    fn allowed(&self, name: &str, custom: Option<fn(&Value) -> bool>) -> bool;
}

impl Reply for ClientResult {
    fn allowed(&self, name: &str, custom: Option<fn(&Value) -> bool>) -> bool {
        match name {
            "ping" => matches!(self, Self::EmptyResult(_)),
            "sampling/createMessage" => matches!(self, Self::CreateMessageResult(_)),
            "roots/list" => matches!(self, Self::ListRootsResult(_)),
            "elicitation/create" => matches!(self, Self::ElicitResult(_)),
            _ => match self {
                Self::CustomResult(value) => custom.is_none_or(|f| f(&value.0)),
                // The untagged wire decoder may select a core variant for
                // a custom result, such as an empty acknowledgement.
                _ => custom.is_some_and(|f| serde_json::to_value(self).is_ok_and(|v| f(&v))),
            },
        }
    }
}

impl Reply for ServerResult {
    fn opaque_input(&self) -> Option<&Value> {
        // A future input request subtype can fall through the untagged
        // result decoder. Preserve it for the host's own validation only.
        if let Self::CustomResult(result) = self
            && result.0.get("resultType").and_then(Value::as_str) == Some("input_required")
            && result.0.get("inputRequests").is_some_and(Value::is_object)
        {
            return Some(&result.0);
        }
        None
    }
    fn allowed(&self, name: &str, custom: Option<fn(&Value) -> bool>) -> bool {
        match name {
            "initialize" => matches!(self, Self::InitializeResult(_)),
            "server/discover" => matches!(self, Self::DiscoverResult(_)),
            "ping" | "logging/setLevel" | "resources/subscribe" | "resources/unsubscribe" => {
                matches!(self, Self::EmptyResult(_))
            }
            "completion/complete" => matches!(self, Self::CompleteResult(_)),
            "prompts/get" => matches!(
                self,
                Self::GetPromptResult(_) | Self::InputRequiredResult(_)
            ),
            "prompts/list" => matches!(self, Self::ListPromptsResult(_)),
            "resources/list" | "resources/directory/read" => {
                matches!(self, Self::ListResourcesResult(_))
            }
            "resources/templates/list" => matches!(self, Self::ListResourceTemplatesResult(_)),
            "resources/read" => matches!(
                self,
                Self::ReadResourceResult(_) | Self::InputRequiredResult(_)
            ),
            "subscriptions/listen" => matches!(self, Self::SubscriptionsListenResult(_)),
            "tools/list" => matches!(self, Self::ListToolsResult(_)),
            "tools/call" => match self {
                Self::CallToolResult(_)
                | Self::InputRequiredResult(_)
                | Self::CreateTaskResult(_)
                | Self::EmptyResult(_)
                | Self::TaskAckResult(_) => true,
                Self::CustomResult(result) => result
                    .0
                    .as_object()
                    .is_some_and(|o| o.len() == 1 && o.get("_meta").is_some_and(Value::is_object)),
                _ => false,
            },
            "tasks/get" => matches!(self, Self::GetTaskResult(_)),
            "tasks/update" | "tasks/cancel" => {
                matches!(self, Self::TaskAckResult(_) | Self::EmptyResult(_))
            }
            "skills/list" => matches!(self, Self::ListSkillsResult(_)),
            "skills/get" => matches!(self, Self::GetSkillResult(_)),
            _ => match self {
                Self::CustomResult(value) => custom.is_none_or(|f| f(&value.0)),
                // The untagged wire decoder may select a core variant for
                // a custom result, such as an empty acknowledgement.
                _ => custom.is_some_and(|f| serde_json::to_value(self).is_ok_and(|v| f(&v))),
            },
        }
    }
}
