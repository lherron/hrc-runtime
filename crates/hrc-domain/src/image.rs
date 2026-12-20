//! seat.image.put: write an image on a seat's home machine and return its path.
//! Thin owner call to POST /v1/sessions/images; HRC owns validation, routing,
//! file naming and 7-day cleanup. Unkeyed: a repeat writes another file that
//! ages out.
use crate::{
    owner::{self, OwnerCall},
    summon::invalid,
};
use cardo_runtime::service::DispatchFailure;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub const OPERATION: &str = "seat.image.put";
pub const ROUTE: &str = "/v1/sessions/images";
pub const TIMEOUT: Duration = Duration::from_secs(90);

pub fn declaration() -> Value {
    crate::declarations::described(json!({
        "name": OPERATION,
        "fences": "none",
        "effect": "write",
        "long": true,
        "holds": true,
        "timeout": TIMEOUT.as_secs(),
        "description": "Write an image (PNG, JPEG, GIF or WebP, up to 20 MiB decoded) to the seat's home node and return its absolute path on that node. Sends nothing to the seat.",
        "input": {
            "kind": "object",
            "fields": {
                "session_ref": {"kind": "string"},
                "data": {"kind": "string"}
            },
            "required": ["session_ref", "data"]
        },
        "output": {
            "kind": "object",
            "fields": {
                "path": {"kind": "string"},
                "node": {"kind": "string"},
                "media_type": {"kind": "string"},
                "bytes": {"kind": "integer"}
            },
            "required": ["path", "node", "media_type", "bytes"]
        }
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    session_ref: String,
    data: String,
}

#[derive(Debug)]
pub struct SeatImagePut {
    session_ref: String,
    data: String,
}

impl SeatImagePut {
    pub fn parse(args: Value) -> Result<Self, DispatchFailure> {
        let args: Args = serde_json::from_value(args).map_err(|e| invalid(&e.to_string()))?;
        if args.session_ref.trim().is_empty() {
            return Err(invalid("session_ref must not be empty"));
        }
        Ok(Self {
            session_ref: args.session_ref,
            data: args.data,
        })
    }

    pub fn request(&self) -> Value {
        json!({
            "sessionRef": self.session_ref,
            "data": self.data,
        })
    }

    pub fn run(self, owner: &dyn OwnerCall) -> Result<Value, DispatchFailure> {
        Self::receipt(owner::post(owner, ROUTE, &self.request())?)
    }

    pub fn receipt(response: Value) -> Result<Value, DispatchFailure> {
        let nonempty = |value: &Value| value.as_str().is_some_and(|s| !s.is_empty());
        if !nonempty(&response["path"])
            || !nonempty(&response["node"])
            || !nonempty(&response["mediaType"])
            || response["bytes"].as_u64().is_none()
        {
            return Err(DispatchFailure {
                code: "hrc_response_invalid".into(),
                message: "HRC omitted required image response fields".into(),
                details: json!({}),
            });
        }
        Ok(json!({
            "path": response["path"],
            "node": response["node"],
            "media_type": response["mediaType"],
            "bytes": response["bytes"],
        }))
    }
}
