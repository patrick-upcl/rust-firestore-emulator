use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

use crate::{Value, auth};

/// Who sends a request, according to its `Authorization` header or metadata.
#[derive(Clone, Debug)]
pub enum Caller {
    /// `Bearer owner`, as server SDKs send to an emulator: has full access.
    Owner,
    /// Rules decide.
    Client {
        /// The `request.auth` variable, `Null` when signed out.
        auth:    Value,
        /// The project that issued the token.
        project: Option<String>,
    },
    /// Sent something else, which is an error where rules apply and never means "signed out".
    Unknown,
}

impl Caller {
    /// Reads the value of an `Authorization` header. The signature and expiry of a token are not
    /// checked.
    pub fn from_authorization(header: Option<&[u8]>) -> Self {
        let Some(header) = header else {
            return Self::Client {
                auth:    Value::Null,
                project: None,
            };
        };
        let token = std::str::from_utf8(header).ok().and_then(|credentials| {
            let (scheme, token) = credentials.split_once(' ')?;
            let known = ["Bearer", "Firebase"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s));
            known.then_some(token.trim())
        });
        if token == Some("owner") {
            return Self::Owner;
        }
        token.and_then(Self::from_token).unwrap_or(Self::Unknown)
    }

    fn from_token(token: &str) -> Option<Self> {
        let mut parts = token.split('.');
        let (Some(_), Some(payload), Some(_), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let payload = BASE64_URL_SAFE_NO_PAD.decode(payload).ok()?;
        let payload: serde_json::Value = serde_json::from_slice(&payload).ok()?;
        let claim = |name| payload.get(name)?.as_str().filter(|text| !text.is_empty());
        Some(Self::Client {
            auth:    auth(claim("sub")?, json_value(&payload)),
            project: claim("aud").map(str::to_owned),
        })
    }
}

fn json_value(json: &serde_json::Value) -> Value {
    match json {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(value) => Value::Bool(*value),
        serde_json::Value::Number(value) => match value.as_i64() {
            Some(value) => Value::Int(value),
            None => value.as_f64().map_or(Value::Null, Value::Float),
        },
        serde_json::Value::String(value) => value.as_str().into(),
        serde_json::Value::Array(items) => Value::list(items.iter().map(json_value)),
        serde_json::Value::Object(entries) => {
            Value::map(entries.iter().map(|(k, v)| (k.as_str(), json_value(v))))
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};

    use super::Caller;
    use crate::Value;

    #[test]
    fn reads_every_kind_of_header() {
        let token = |payload: &str| format!("e30.{}.", BASE64_URL_SAFE_NO_PAD.encode(payload));
        let alice = token(r#"{"sub":"alice","aud":"p","iat":0,"exp":3600}"#);
        for scheme in ["Bearer", "bearer", "Firebase"] {
            let owner = Caller::from_authorization(Some(format!("{scheme} owner").as_bytes()));
            assert!(matches!(owner, Caller::Owner));
            let client = Caller::from_authorization(Some(format!("{scheme} {alice}").as_bytes()));
            assert!(matches!(
                client,
                Caller::Client { auth: Value::Map(_), project: Some(project) } if project == "p"
            ));
        }
        assert!(matches!(
            Caller::from_authorization(None),
            Caller::Client {
                auth:    Value::Null,
                project: None,
            }
        ));
        for header in [
            "".to_owned(),
            "owner".to_owned(),
            "Basic owner".to_owned(),
            "Bearer ".to_owned(),
            "Bearer a.b".to_owned(),
            "Bearer a.!.c".to_owned(),
            format!("Bearer {}", token("{}")),
            format!("Bearer {}", token(r#"{"sub":""}"#)),
            format!("Bearer {}", token("[]")),
            format!("Bearer {alice}.x"),
        ] {
            let caller = Caller::from_authorization(Some(header.as_bytes()));
            assert!(matches!(caller, Caller::Unknown), "{header}: {caller:?}");
        }
        let caller = Caller::from_authorization(Some(b"Bearer \xff"));
        assert!(matches!(caller, Caller::Unknown));
    }
}
