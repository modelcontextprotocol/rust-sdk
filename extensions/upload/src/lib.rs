//! A bounded in-memory upload example. Each request replaces a named buffer.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use rmcp::{
    ErrorData, RoleServer,
    extension::{Extension, Method, RegistrationError},
    model::{JsonObject, ResultType},
};
use serde::{Deserialize, Serialize};

pub const ID: &str = "example.org/upload";

const MAX_BYTES: usize = 1024 * 1024;
const MAX_FILES: usize = 16;

#[derive(Serialize, Deserialize)]
pub struct Upload {
    pub name: String,
    pub bytes: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    pub result_type: ResultType,
    pub size: usize,
}

pub fn method() -> Result<Method<Upload, Receipt>, RegistrationError> {
    Method::new("example.org/upload/put")
}

pub fn extension() -> Result<Extension<RoleServer>, RegistrationError> {
    let files = Arc::new(Mutex::new(HashMap::<String, Vec<u8>>::new()));
    Ok(
        Extension::new(ID, JsonObject::new()).request(method()?, move |upload, _| {
            let files = files.clone();
            async move {
                if upload.name.is_empty()
                    || upload.name.len() > 128
                    || upload.bytes.len() > MAX_BYTES
                {
                    return Err(ErrorData::invalid_params(
                        "invalid upload name or size",
                        None,
                    ));
                }
                let mut files = files
                    .lock()
                    .map_err(|_| ErrorData::internal_error("storage unavailable", None))?;
                if !files.contains_key(&upload.name) && files.len() >= MAX_FILES {
                    return Err(ErrorData::invalid_params("upload capacity reached", None));
                }
                let size = upload.bytes.len();
                files.insert(upload.name, upload.bytes);
                Ok(Receipt {
                    result_type: ResultType::COMPLETE,
                    size,
                })
            }
        }),
    )
}
