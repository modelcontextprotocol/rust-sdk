//! Count incoming requests by method without recording parameters or credentials.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use rmcp::{
    ErrorData, RoleServer,
    extension::{Extension, Middleware, MiddlewareFuture, Next, ReceiveContext},
    model::{ClientRequest, JsonObject, ServerResult},
};

#[derive(Clone, Default)]
pub struct Counts(Arc<Mutex<BTreeMap<String, usize>>>);

impl Counts {
    pub fn snapshot(&self) -> BTreeMap<String, usize> {
        self.0.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    pub fn extension(&self) -> Extension<RoleServer> {
        Extension::new("example.org/request-counts", JsonObject::new()).layer(self.clone())
    }
}

impl Middleware<RoleServer> for Counts {
    fn receive<'a>(
        &'a self,
        request: ClientRequest,
        _: ReceiveContext<'a, RoleServer>,
        next: Next<'a, ClientRequest, ServerResult, ErrorData>,
    ) -> MiddlewareFuture<'a, Result<ServerResult, ErrorData>> {
        // Custom method names are peer-controlled. Never use them as metric labels.
        let label = match &request {
            ClientRequest::CustomRequest(_) => "custom",
            _ => request.method(),
        };
        {
            let mut counts = self.0.lock().unwrap_or_else(|err| err.into_inner());
            let count = counts.entry(label.to_owned()).or_default();
            *count = count.saturating_add(1);
        }
        next.run(request)
    }
}
