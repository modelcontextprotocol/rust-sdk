//! SEP-3371 checked extension registration, custom methods and JSON-RPC middleware.
//!
//! Create an extension server or client, register packages and application
//! layers in the order they should run, then call [Builder::build] before
//! serving. Ordinary SDK calls use the registered layers automatically.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    ErrorData, Service,
    model::{CustomResult, ExtensionCapabilities, JsonObject},
    service::{MaybeBoxFuture, MaybeSendFuture, NotificationContext, RequestContext, ServiceRole},
};

/// Future returned by middleware. Honors the SDK local feature.
pub type MiddlewareFuture<'a, T> = MaybeBoxFuture<'a, T>;

mod method;
mod middleware;
mod role;
pub use method::{Method, Notice};
pub(crate) use middleware::Outbound;
pub use middleware::{Middleware, Next, ReceiveContext, Wrapped};
pub use role::Role;

/// Internal bridge for service adapters. A configured service may have
/// handlers and capabilities without any outbound layers.
#[doc(hidden)]
pub struct PeerMiddleware<R: ServiceRole>(pub(crate) Option<Arc<dyn Outbound<R>>>);

/// A failed check never installs a subset of an extension.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegistrationError {
    #[error("service already configured, register all extensions on the same builder")]
    AlreadyConfigured,
    #[error("invalid or reserved method: {0}")]
    ReservedMethod(String),
    #[error("invalid or duplicate extension: {0}")]
    DuplicateExtension(String),
    #[error("extension {extension} conflicts on method {method}")]
    DuplicateMethod { extension: String, method: String },
    #[error("extension {extension} requires {requirement}")]
    Dependency {
        extension: String,
        requirement: String,
    },
}

type Handler<C, T> =
    Box<dyn Fn(Option<Value>, C) -> MaybeBoxFuture<'static, Result<T, ErrorData>> + Send + Sync>;
type RequestHandler<R> = (role::Validator, Handler<RequestContext<R>, CustomResult>);
type Requirement<R> = (
    String,
    Box<dyn Fn(&<R as Role>::Capabilities) -> bool + Send + Sync>,
);
type Layer<R> = Box<dyn Middleware<R>>;

/// Contributions assembled by an independently versioned package.
pub struct Extension<R: Role> {
    id: String,
    settings: JsonObject,
    requirements: Vec<Requirement<R>>,
    requests: Vec<(String, RequestHandler<R>)>,
    notifications: Vec<(String, Handler<NotificationContext<R>, ()>)>,
    layers: Vec<Layer<R>>,
}

fn parse<P: DeserializeOwned + 'static>(params: Option<Value>) -> Result<P, ErrorData> {
    // A metadata-only request decodes to {} after the SDK removes _meta.
    let params = params.filter(|v| {
        !(std::any::TypeId::of::<P>() == std::any::TypeId::of::<()>()
            && v.as_object().is_some_and(JsonObject::is_empty))
    });
    serde_json::from_value(params.unwrap_or(Value::Null))
        .map_err(|_| ErrorData::invalid_params("invalid extension parameters", None))
}

impl<R: Role> Extension<R> {
    /// Declare the entry in the local capabilities' extensions map.
    pub fn new(id: impl Into<String>, settings: JsonObject) -> Self {
        Self {
            id: id.into(),
            settings,
            requirements: vec![],
            requests: vec![],
            notifications: vec![],
            layers: vec![],
        }
    }
    /// Inspect the complete local capability set at build time.
    pub fn requires(
        mut self,
        description: impl Into<String>,
        check: impl Fn(&R::Capabilities) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.requirements
            .push((description.into(), Box::new(check)));
        self
    }
    /// Install a typed request handler. Invalid data never reaches the callback.
    pub fn request<P, T, F, Fut>(mut self, method: Method<P, T>, handler: F) -> Self
    where
        P: DeserializeOwned + Send + 'static,
        T: Serialize + DeserializeOwned + 'static,
        F: Fn(P, RequestContext<R>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T, ErrorData>> + MaybeSendFuture + 'static,
    {
        self.requests.push((
            method.name,
            (
                role::Validator::of::<T>(),
                Box::new(move |params, ctx| {
                    let future = parse(params).map(|params| handler(params, ctx));
                    Box::pin(async move {
                        let result = future?.await?;
                        serde_json::to_value(result)
                            .ok()
                            .filter(Value::is_object)
                            .map(CustomResult::new)
                            .ok_or_else(|| {
                                ErrorData::internal_error("invalid extension result", None)
                            })
                    })
                }),
            ),
        ));
        self
    }
    /// Install a one-way handler in the same namespace as requests.
    pub fn notification<P, F, Fut>(mut self, notice: Notice<P>, handler: F) -> Self
    where
        P: DeserializeOwned + Send + 'static,
        F: Fn(P, NotificationContext<R>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), ErrorData>> + MaybeSendFuture + 'static,
    {
        self.notifications.push((
            notice.name,
            Box::new(move |params, ctx| {
                let future = parse(params).map(|params| handler(params, ctx));
                Box::pin(async move { future?.await })
            }),
        ));
        self
    }
    /// Append a layer, preserving package order.
    pub fn layer(mut self, layer: impl Middleware<R>) -> Self {
        self.layers.push(Box::new(layer));
        self
    }
}

/// Immutable, reusable middleware stack. Clones share the same configuration.
pub struct Stack<R: Role>(Arc<Registry<R>>);
impl<R: Role> Clone for Stack<R> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// Configure a server before starting its existing service lifecycle.
#[cfg(feature = "server")]
pub type Server<S> = Builder<crate::RoleServer, S>;

/// Configure a client using the same registration rules as a server.
#[cfg(feature = "client")]
pub type Client<S> = Builder<crate::RoleClient, S>;

/// Collect extensions on a service. The first layer added is the outermost.
/// Dependencies are checked at build time and never rearrange layers.
pub struct Builder<R: Role, S> {
    service: S,
    registry: Registry<R>,
}

impl<R: Role, S: Service<R>> Builder<R, S> {
    /// Start configuring extensions on this service.
    pub fn new(service: S) -> Self {
        Self {
            service,
            registry: Registry::default(),
        }
    }

    /// Append a package atomically. An ID declared by the handler is reserved.
    pub fn register(&mut self, extension: Extension<R>) -> Result<(), RegistrationError> {
        if R::entries(R::caps(&mut self.service.get_info()))
            .as_ref()
            .is_some_and(|entries| entries.contains_key(&extension.id))
        {
            return Err(RegistrationError::DuplicateExtension(extension.id));
        }
        self.registry.register(extension)
    }

    /// Insert an application layer at this point in the execution order.
    pub fn layer(&mut self, layer: impl Middleware<R>) {
        self.registry.layers.push(Box::new(layer));
    }

    /// Successfully registered packages in execution order, independent of
    /// the wire capability map's key order.
    pub fn extension_ids(&self) -> impl ExactSizeIterator<Item = &str> {
        self.registry.order.iter().map(String::as_str)
    }

    /// Validate the complete local configuration and freeze it before serving.
    pub fn build(self) -> Result<Wrapped<R, S>, RegistrationError> {
        // A second wrapper could hide method collisions or replace the send stack.
        if self.service.peer_middleware().is_some() {
            return Err(RegistrationError::AlreadyConfigured);
        }
        let mut info = self.service.get_info();
        let capabilities = R::caps(&mut info);
        let registry = self.registry;
        for (id, settings) in &registry.entries {
            if R::entries(capabilities)
                .get_or_insert_default()
                .insert(id.clone(), settings.clone())
                .is_some()
            {
                return Err(RegistrationError::DuplicateExtension(id.clone()));
            }
        }
        for (id, (description, check)) in &registry.requirements {
            if !check(capabilities) {
                return Err(RegistrationError::Dependency {
                    extension: id.clone(),
                    requirement: description.clone(),
                });
            }
        }
        Ok(Wrapped {
            service: self.service,
            stack: Stack(Arc::new(registry)),
            info,
        })
    }
}

struct Registry<R: Role> {
    entries: ExtensionCapabilities,
    order: Vec<String>,
    requirements: Vec<(String, Requirement<R>)>,
    requests: BTreeMap<String, RequestHandler<R>>,
    notifications: BTreeMap<String, Handler<NotificationContext<R>, ()>>,
    layers: Vec<Layer<R>>,
}

impl<R: Role> Default for Registry<R> {
    fn default() -> Self {
        Self {
            entries: Default::default(),
            order: vec![],
            requirements: vec![],
            requests: Default::default(),
            notifications: Default::default(),
            layers: vec![],
        }
    }
}

impl<R: Role> Registry<R> {
    /// Check all names before adding any of the package's contributions.
    fn register(&mut self, extension: Extension<R>) -> Result<(), RegistrationError> {
        let Extension {
            id,
            settings,
            requirements,
            requests,
            notifications,
            layers,
        } = extension;
        if id.trim().is_empty() || self.entries.contains_key(&id) {
            return Err(RegistrationError::DuplicateExtension(id));
        }
        let mut names = BTreeSet::new();
        for name in requests
            .iter()
            .map(|(n, _)| n)
            .chain(notifications.iter().map(|(n, _)| n))
        {
            if !names.insert(name)
                || self.requests.contains_key(name)
                || self.notifications.contains_key(name)
            {
                return Err(RegistrationError::DuplicateMethod {
                    extension: id,
                    method: name.clone(),
                });
            }
        }
        self.requirements
            .extend(requirements.into_iter().map(|req| (id.clone(), req)));
        self.order.push(id.clone());
        self.entries.insert(id, settings);
        self.requests.extend(requests);
        self.notifications.extend(notifications);
        self.layers.extend(layers);
        Ok(())
    }
}
