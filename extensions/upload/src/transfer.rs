//! An operator-approved loopback store. No MCP credential or arbitrary destination.
use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use bytes::Bytes;
use jiff::Timestamp;
use reqwest::{
    Client, Method, Request,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
};
use rmcp::ServiceError::{self, UnexpectedResponse};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::FileInput;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Target {
    file_id: String,
    url: String,
    credentials: String,
    method: Option<String>,
    headers: Option<BTreeMap<String, String>>,
    form: Option<Form>,
    expires_at: Option<String>,
    #[serde(rename = "_meta")]
    _meta: Option<BTreeMap<String, serde::de::IgnoredAny>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Form {
    fields: Vec<Field>,
    file_field: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Field {
    name: String,
    value: String,
}

// In a target (unlike FileInput), null members are absent.
fn omit_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(omit_nulls);
        }
        Value::Array(items) => items.iter_mut().for_each(omit_nulls),
        _ => {}
    }
}

fn multipart(form: Form, file: &FileInput, bytes: Bytes) -> Result<(String, Bytes), ServiceError> {
    let valid =
        |s: &str| !s.is_empty() && !s.contains(['"', '\\']) && !s.chars().any(char::is_control);
    if !valid(&form.file_field) {
        return Err(UnexpectedResponse);
    }
    let boundary = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let mut body = Vec::new();
    for Field { name, value } in form.fields {
        if !valid(&name) || name == form.file_field || value.contains(['\r', '\n', '\0']) {
            return Err(UnexpectedResponse);
        }
        body.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .bytes(),
        );
    }

    let filename = file
        .name
        .as_deref()
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .filter(|s| !matches!(*s, "" | "." | ".."))
        .unwrap_or("file")
        .replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A");
    let mime = file
        .mime_type
        .parse::<mime::Mime>()
        .ok()
        .filter(|m| m.type_() != mime::STAR && m.subtype() != mime::STAR)
        .unwrap_or(mime::APPLICATION_OCTET_STREAM);
    let header = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"{filename}\"\r\n\
         Content-Type: {mime}\r\n\r\n",
        form.file_field
    );
    body.extend_from_slice(header.as_bytes());
    body.extend_from_slice(&bytes);
    body.extend(format!("\r\n--{boundary}--\r\n").bytes());
    Ok((
        format!("multipart/form-data; boundary={boundary}"),
        body.into(),
    ))
}

fn request(
    client: &Client,
    origin: SocketAddr,
    target: &Value,
    file: &FileInput,
    bytes: Bytes,
) -> Result<Request, ServiceError> {
    let mut raw = target.clone();
    omit_nulls(&mut raw);
    let target: Target = serde_json::from_value(raw).map_err(|_| UnexpectedResponse)?;
    let prefix = format!("http://{origin}/uploads/");
    let token = target.url.strip_prefix(&prefix).ok_or(UnexpectedResponse)?;
    let id = Uuid::parse_str(token).map_err(|_| UnexpectedResponse)?;
    if !origin.ip().is_loopback()
        || id.get_version() != Some(uuid::Version::Random)
        || id.get_variant() != uuid::Variant::RFC4122
        || id.to_string() != token
        || target.credentials != "omit"
        || target.file_id != file.id
        || bytes.is_empty()
        || bytes.len() as u64 != file.size
    {
        return Err(UnexpectedResponse);
    }
    if let Some(expires) = target.expires_at {
        let expires = expires.to_ascii_uppercase().replace('Z', "+00:00");
        let deadline = Timestamp::strptime("%Y-%m-%dT%H:%M:%S%.f%:z", expires)
            .map_err(|_| UnexpectedResponse)?;
        if deadline <= Timestamp::now() {
            return Err(UnexpectedResponse);
        }
    }

    let mut content_type = None;
    for (name, value) in target.headers.unwrap_or_default() {
        if !name.eq_ignore_ascii_case("Content-Type") || content_type.replace(value).is_some() {
            return Err(UnexpectedResponse);
        }
    }
    let method = match target.method.as_deref().unwrap_or("PUT") {
        "PUT" => Method::PUT,
        "POST" => Method::POST,
        _ => return Err(UnexpectedResponse),
    };
    let body = match target.form {
        Some(form) if method == Method::POST && content_type.is_none() => {
            let (kind, body) = multipart(form, file, bytes)?;
            content_type = Some(kind);
            body
        }
        Some(_) => return Err(UnexpectedResponse),
        None => bytes,
    };
    let mut req = client
        .request(method, target.url)
        .header(CONTENT_LENGTH, body.len());
    if let Some(kind) = content_type {
        req = req.header(CONTENT_TYPE, kind);
    }
    req.body(body).build().map_err(|_| UnexpectedResponse)
}

pub(crate) async fn send(
    origin: SocketAddr,
    target: &Value,
    file: &FileInput,
    bytes: Bytes,
) -> Result<(), ServiceError> {
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| UnexpectedResponse)?;
    let req = request(&client, origin, target, file, bytes)?;
    // Discard HTTP errors: their URLs can contain bearer secrets.
    let response = client.execute(req).await.map_err(|_| UnexpectedResponse)?;
    if !response.status().is_success() {
        return Err(UnexpectedResponse);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn prepare(extra: Value) -> Result<Request, ServiceError> {
        let mut target = json!({
            "fileId":"f", "credentials":"omit",
            "url":"http://127.0.0.1:8080/uploads/606bc41e-efdf-4368-bbf4-d5eb69a3767f"
        });
        target
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let file = serde_json::from_value(json!({
            "id":"f", "name":"a/b\\résumé\"\r\n", "mimeType":"text/plain", "size":3
        }))
        .unwrap();
        request(
            &Client::new(),
            "127.0.0.1:8080".parse().unwrap(),
            &target,
            &file,
            Bytes::from_static(b"abc"),
        )
    }

    #[test]
    fn reject_unapproved_targets() {
        for extra in [
            json!({"fileId":"other"}),
            json!({"credentials":"include"}),
            json!({"path":"/other"}),
            json!({"url":"http://127.0.0.1:8080@elsewhere.invalid/uploads/token"}),
            json!({"method":"DELETE"}),
            json!({"headers":{"Authorization":"x"}}),
            json!({"headers":{"Content-Type":"a","content-type":"b"}}),
            json!({"expiresAt":"2000-01-01T00:00:00Z"}),
            json!({"unknown":true}),
            json!({"form":{"fileField":"data","fields":[]}}),
            json!({"method":"POST","form":{"fileField":"x","fields":[{"name":"x","value":"y"}]}}),
        ] {
            assert!(prepare(extra).is_err());
        }
    }

    #[test]
    fn raw_upload_preserves_header_policy() {
        let put = prepare(
            json!({"path":null,"_meta":{"ignored":true},"expiresAt":"2099-01-01T00:00:00Z"}),
        )
        .unwrap();
        assert_eq!(put.method(), Method::PUT);
        assert!(!put.headers().contains_key(CONTENT_TYPE));
        let post =
            prepare(json!({"method":"POST","headers":{"content-type":"text/plain"}})).unwrap();
        assert_eq!(post.method(), Method::POST);
        assert_eq!(post.headers()[CONTENT_TYPE], "text/plain");
        assert_eq!(post.headers()[CONTENT_LENGTH], "3");
    }

    #[test]
    fn multipart_keeps_field_order_and_puts_the_file_last() {
        let req = prepare(json!({"method":"POST","form":{
            "fields":[{"name":"a","value":"1"},{"name":"a","value":"2"}],"fileField":"doc"
        }}))
        .unwrap();
        let body = req.body().unwrap().as_bytes().unwrap();
        let boundary = req.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        assert_eq!(
            req.headers()[CONTENT_LENGTH].to_str().unwrap(),
            body.len().to_string()
        );
        let expected = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n2\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"résumé%22%0D%0A\"\r\n\
             Content-Type: text/plain\r\n\r\nabc\r\n--{boundary}--\r\n"
        );
        assert_eq!(body, expected.as_bytes());
    }
}
