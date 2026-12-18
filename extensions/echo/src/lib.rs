//! A typed request shared by an MCP server and its callers.
use rmcp::{
    RoleServer,
    extension::{Extension, Method, RegistrationError},
    model::{JsonObject, ResultType},
};
use serde::{Deserialize, Serialize};

pub const ID: &str = "example.org/echo";

#[derive(Debug, Serialize, Deserialize)]
pub struct Echo {
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EchoResult {
    pub result_type: ResultType,
    pub text: String,
}

pub fn method() -> Result<Method<Echo, EchoResult>, RegistrationError> {
    Method::new("example.org/echo/read")
}

pub fn extension() -> Result<Extension<RoleServer>, RegistrationError> {
    Ok(
        Extension::new(ID, JsonObject::new()).request(method()?, |message, _| async move {
            Ok(EchoResult {
                result_type: ResultType::COMPLETE,
                text: message.text,
            })
        }),
    )
}
