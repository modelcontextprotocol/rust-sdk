//! Typed custom method contracts. Correlation belongs to the existing Peer.
use std::marker::PhantomData;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::RegistrationError;
use crate::{
    Peer, ServiceError,
    model::{CustomNotification, CustomRequest},
    service::ServiceRole,
};

fn check(name: &str) -> Result<(), RegistrationError> {
    // Reserve both roles and both message kinds. Legacy methods are reserved
    // even if a particular peer has negotiated a newer protocol.
    if name.trim().is_empty()
        || matches!(
            name,
            "initialize"
                | "ping"
                | "server/discover"
                | "completion/complete"
                | "logging/setLevel"
                | "prompts/get"
                | "prompts/list"
                | "resources/list"
                | "resources/templates/list"
                | "resources/read"
                | "resources/subscribe"
                | "resources/unsubscribe"
                | "resources/directory/read"
                | "subscriptions/listen"
                | "tools/call"
                | "tools/list"
                | "tasks/get"
                | "tasks/update"
                | "tasks/cancel"
                | "tasks/list"
                | "tasks/result"
                | "skills/list"
                | "skills/get"
                | "sampling/createMessage"
                | "elicitation/create"
                | "roots/list"
                | "notifications/initialized"
                | "notifications/progress"
                | "notifications/cancelled"
                | "notifications/message"
                | "notifications/roots/list_changed"
                | "notifications/resources/updated"
                | "notifications/resources/list_changed"
                | "notifications/tools/list_changed"
                | "notifications/prompts/list_changed"
                | "notifications/subscriptions/acknowledged"
                | "notifications/elicitation/response"
                | "notifications/elicitation/complete"
                | "notifications/tasks"
                | "notifications/tasks/status"
        )
    {
        return Err(RegistrationError::ReservedMethod(name.to_owned()));
    }
    Ok(())
}

/// Custom requests and notifications accept an object, or `()` for no params.
fn encode<P: Serialize>(params: &P) -> Result<Option<Value>, ServiceError> {
    match serde_json::to_value(params) {
        Ok(Value::Null) => Ok(None),
        Ok(value @ Value::Object(_)) => Ok(Some(value)),
        _ => Err(ServiceError::McpError(crate::ErrorData::invalid_params(
            "expected extension parameters to serialize to an object",
            None,
        ))),
    }
}

/// A custom request with parameter type `P` and response type `T`.
#[derive(Debug)]
pub struct Method<P, T> {
    pub(super) name: String,
    types: PhantomData<fn(P) -> T>,
}

impl<P, T> Method<P, T> {
    /// Check the method name before registration or sending.
    pub fn new(name: impl Into<String>) -> Result<Self, RegistrationError> {
        let name = name.into();
        check(&name)?;
        Ok(Self {
            name,
            types: PhantomData,
        })
    }

    /// Construct an ordinary SDK request for callers using cancellation or middleware.
    pub fn request<Q: From<CustomRequest>>(&self, params: &P) -> Result<Q, ServiceError>
    where
        P: Serialize,
        T: DeserializeOwned,
    {
        let mut request = CustomRequest::new(&self.name, encode(params)?);
        request.extensions.insert(super::role::Validator::of::<T>());
        Ok(request.into())
    }

    /// Validate a correlated response. Never include untrusted wire content in errors.
    pub fn decode(&self, result: impl Serialize) -> Result<T, ServiceError>
    where
        T: DeserializeOwned,
    {
        serde_json::to_value(result)
            .and_then(serde_json::from_value)
            .map_err(|_| ServiceError::UnexpectedResponse)
    }

    /// Send and validate the response via the configured peer.
    pub async fn call<R: ServiceRole>(&self, peer: &Peer<R>, params: &P) -> Result<T, ServiceError>
    where
        P: Serialize,
        T: DeserializeOwned,
        R::Req: From<CustomRequest>,
    {
        self.decode(peer.send_request(self.request(params)?).await?)
    }
}

/// A custom one-way notification with parameter type `P`.
#[derive(Debug)]
pub struct Notice<P> {
    pub(super) name: String,
    types: PhantomData<fn(P)>,
}

impl<P> Notice<P> {
    /// Check the method name before registration or sending.
    pub fn new(name: impl Into<String>) -> Result<Self, RegistrationError> {
        let name = name.into();
        check(&name)?;
        Ok(Self {
            name,
            types: PhantomData,
        })
    }

    /// Construct an ordinary SDK notification for use with middleware.
    pub fn notification<N: From<CustomNotification>>(&self, params: &P) -> Result<N, ServiceError>
    where
        P: Serialize,
    {
        Ok(CustomNotification::new(&self.name, encode(params)?).into())
    }

    /// Send via the configured peer, without expecting a JSON-RPC response.
    pub async fn send<R: ServiceRole>(&self, peer: &Peer<R>, params: &P) -> Result<(), ServiceError>
    where
        P: Serialize,
        R::Not: From<CustomNotification>,
    {
        peer.send_notification(self.notification(params)?).await
    }
}
