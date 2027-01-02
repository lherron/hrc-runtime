use serde_json::{Value, json};

/// Describe an operation's input fields for protocol 3 discovery.
pub(crate) fn described(mut declaration: Value) -> Value {
    let summon = declaration["name"] == crate::summon::OPERATION;
    for (name, field) in declaration["input"]["fields"]
        .as_object_mut()
        .expect("input fields")
    {
        field["description"] = json!(match name.as_str() {
            "session_ref" if summon =>
                "The seat: its scope followed by /lane:<lane>, usually /lane:main.",
            "body" if summon => "The seat's first message.",
            "images" =>
                "Absolute paths of png, jpg, gif or webp files on the node that receives the call, attached to the first message; each path is also appended to it.",
            "cwd" => "Working directory override for this birth.",
            "project_root" => "Project root override for this birth.",
            "prior_host_session_id" =>
                "With continuation resume: the predecessor host session to continue.",
            "prior" => "With continuation resume: continue the session's recorded predecessor.",
            "viewer_window" => "Open the seat's viewer in this window.",
            "no_viewer" => "Open no operator viewer for this birth.",
            "restart_style" => "reuse_pty (default) or fresh_pty.",
            "session_ref" => "The HRC seat scope followed by /lane:main.",
            "host_session_id" => "The selected HRC host session identifier.",
            "expected_generation" => "The HRC generation that must still be current.",
            "fresh" =>
                "When the seat's scope is occupied, start a new seat beside it (HRC suffixes its name) instead of refusing.",
            "confirm" =>
                "Start the seat if it is free; if it is occupied, refuse with session_scope_confirmation_required and a free seat beside it to confirm.",
            "confirmed_task_id" =>
                "With confirm: the proposed seat's task id, to start that one. Use a new request_id.",
            "continuation" =>
                "Use \"resume\" to continue the seat's recorded conversation or \"fresh\" to start a new one.",
            "request_id" => "The request identity HRC uses to replay a summon.",
            "provision" =>
                "Scalar profile overrides for this birth, such as {\"model\":\"fable\"}.",
            "text" => "The literal text to deliver to the seat.",
            "data" => "Image bytes encoded in standard base64 with padding.",
            "enter" => "Submit the literal text; defaults to true.",
            "delivery" => "Enqueue literal input or steer the current generation.",
            "principal_ref" => "The origin principal for an HRC steer submission.",
            "idempotency_key" => "The replay key passed verbatim to HRC's steer route.",
            "subject" => "Whether the annotation belongs to the seat or a generation.",
            "generation" => "The generation addressed by a generation annotation.",
            "ns" => "The annotation namespace.",
            "kind" => "The annotation kind within its namespace.",
            "id" => "The annotation identifier within its kind.",
            "body" => "The annotation body stored by HRC.",
            "expect" => "HRC annotation preconditions: generation, attentionAt or updatedAt.",
            "action" => "The action to append to the annotation ledger.",
            "attributes" => "The action's optional attributes.",
            _ => unreachable!("undescribed HRC field: {name}"),
        });
    }
    let seat = "agent:example:project:hrc-runtime:task:example/lane:main";
    let args = match declaration["name"].as_str().expect("operation name") {
        "seat.summon" => json!({"session_ref":seat,"request_id":"example-request"}),
        "seat.send" => {
            json!({"session_ref":seat,"host_session_id":"example-host-session","expected_generation":1,"text":"Continue the task."})
        }
        "seat.image.put" => {
            json!({"session_ref":seat,"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="})
        }
        name => {
            let mut args = json!({"session_ref":seat,"subject":"seat","ns":"example","kind":"card","id":"one"});
            match name {
                "seat.annotation.put" => args["body"] = json!({"text":"Ready for review"}),
                "seat.annotation.act" => args["action"] = json!("sent"),
                "seat.annotation.get" | "seat.annotation.delete" => (),
                _ => unreachable!("undeclared HRC operation: {name}"),
            }
            args
        }
    };
    declaration["examples"] = json!([{"args":args,"note":"Replace example seat and host identifiers with current HRC values."}]);
    declaration
}

/// The ops-only HRC provider.
pub fn declarations() -> Value {
    json!({"provider":"hrc","version":"1","node_families":[],"node_types":[],"operations":[
        crate::summon::declaration(),crate::send::declaration(),crate::image::declaration(),
        crate::annotation::get_declaration(),crate::annotation::put_declaration(),
        crate::annotation::act_declaration(),crate::annotation::delete_declaration()
    ]})
}
