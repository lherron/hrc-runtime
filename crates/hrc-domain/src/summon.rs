//! seat.summon: HRC's one summon (T-17118). The kernel op and
//! `POST /v1/seats/summon` parse the same arguments here and run the same
//! owner routes: placement and declaration resolve, then claim-and-start, or
//! resume-continuation and its run. Placement, claims, replay and the forward
//! to the seat's home are HRC's.
use crate::{
    HrcError,
    owner::{self, OwnerCall},
};
use cardo_runtime::service::DispatchFailure;
use serde::Deserialize;
use serde_json::{Map, Value, json};

pub const OPERATION: &str = "seat.summon";
/// The HTTP door on hrc.sock: same body as the op's arguments, same answer.
pub const ROUTE: &str = "/v1/seats/summon";
/// Prefix of `roster_claims.idempotency_key` for plain, fresh, and confirm summons.
pub const CLAIM_KEY_PREFIX: &str = "hrc-kernel-summon-";
/// Prefix of the resume key passed to resume-continuation and `/v1/turns`.
pub const RESUME_KEY_PREFIX: &str = "hrc-kernel-summon-resume-";
const UNQUALIFIED: &str = "session_ref must be <scopeRef>/lane:<lane>";

pub fn declaration() -> Value {
    let string = || json!({"kind":"string"});
    let boolean = || json!({"kind":"boolean"});
    crate::declarations::described(json!({"name":OPERATION,"fences":"none","effect":"write",
        "description":"Summon a seat through HRC: placement, declaration, claim-and-start, run on the seat's home node. HRC owns replay; reuse request_id on retry. fresh allows a new seat beside an occupied scope (else refused). confirm starts a free seat, and refuses an occupied one with session_scope_confirmation_required and a free seat to propose (detail.scopeConfirmation); a second call with confirm and confirmed_task_id (and a new request_id) starts that one. continuation \"fresh\" explicitly starts a new conversation and may be combined with fresh or confirm. continuation \"resume\" continues the seat's latest recorded conversation in a successor session, refuses with no_resumable_continuation or resume_runtime_live, never starts fresh, and replays safely under request_id (kept separate from plain or fresh summons sharing the same request_id). body is the seat's first message; images, with or without a body, are absolute paths on the node that receives the call, attached to it. provision overrides the profile for this birth with scalar directives (harness, model_provider, model, reasoning_effort, presentation, node, approval, remote); node names the home of a seat that has none. summon_directives in the answer is what the launch was resolved with.",
        "input":{"kind":"object","fields":{"session_ref":string(),"fresh":boolean(),"confirm":boolean(),"confirmed_task_id":string(),"continuation":string(),"request_id":string(),
            "provision":{"kind":"map","values":{"kind":"json"}},"body":string(),"images":{"kind":"array","items":{"kind":"string"}},
            "cwd":string(),"project_root":string(),"prior_host_session_id":string(),"prior":boolean(),
            "viewer_window":string(),"no_viewer":boolean(),"restart_style":string()},"required":["session_ref","request_id"]},
        "output":{"kind":"object","fields":{"session_ref":string(),"host_session_id":string(),"runtime_id":string(),"status":string(),"replayed":boolean(),"summon_directives":json!({"kind":"json"}),"hrc":{"kind":"json"}},"required":["session_ref","host_session_id","runtime_id","status","replayed","hrc"]}}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summon {
    session_ref: String,
    #[serde(default)]
    fresh: bool,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    confirmed_task_id: Option<String>,
    #[serde(default)]
    continuation: Option<Continuation>,
    request_id: String,
    #[serde(default)]
    provision: Option<Map<String, Value>>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    images: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    project_root: Option<String>,
    #[serde(default)]
    prior_host_session_id: Option<String>,
    #[serde(default)]
    prior: bool,
    #[serde(default)]
    viewer_window: Option<String>,
    #[serde(default)]
    no_viewer: bool,
    #[serde(default)]
    restart_style: Option<RestartStyle>,
    /// Who asked, for the origin of a resume's first turn. Set by the door.
    #[serde(skip)]
    caller: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Continuation {
    Resume,
    Fresh,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum RestartStyle {
    ReusePty,
    FreshPty,
}
impl RestartStyle {
    fn wire(self) -> &'static str {
        match self {
            Self::ReusePty => "reuse_pty",
            Self::FreshPty => "fresh_pty",
        }
    }
}

pub fn invalid(message: &str) -> DispatchFailure {
    DispatchFailure {
        code: "invalid_input".into(),
        message: message.into(),
        details: json!({}),
    }
}

/// An image's content type by extension, as the attachment carries it.
pub fn image_type(path: &str) -> Option<&'static str> {
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

impl Summon {
    pub fn parse(args: Value) -> Result<Self, DispatchFailure> {
        let args: Self = serde_json::from_value(args).map_err(|e| invalid(&e.to_string()))?;
        let session = hrc_common::scope::parse_session_ref(&args.session_ref).map_err(|_| {
            invalid("session_ref must be <scopeRef>/lane:<lane>, such as agent:<a>:project:<p>:task:<t>/lane:main")
        })?;
        if session.scope_ref != args.session_ref.split('/').next().unwrap_or_default() {
            return Err(invalid("session_ref must name a canonical scope"));
        }
        if args.request_id.trim().is_empty() {
            return Err(invalid("request_id must not be empty"));
        }
        let is_resume = args.continuation == Some(Continuation::Resume);
        if args.fresh && is_resume {
            return Err(invalid(
                "fresh and continuation \"resume\" are mutually exclusive",
            ));
        }
        if args.confirm && (args.fresh || is_resume) {
            return Err(invalid(
                "confirm excludes fresh and continuation \"resume\"",
            ));
        }
        if args.confirmed_task_id.is_some() && !args.confirm {
            return Err(invalid("confirmed_task_id needs confirm"));
        }
        if args.prior && args.prior_host_session_id.is_some() {
            return Err(invalid("prior and prior_host_session_id conflict"));
        }
        if (args.prior || args.prior_host_session_id.is_some()) && !is_resume {
            return Err(invalid(
                "prior and prior_host_session_id need continuation \"resume\"",
            ));
        }
        if args.body.as_deref().is_some_and(|b| b.trim().is_empty()) {
            return Err(invalid("body must not be empty"));
        }
        for image in &args.images {
            if image_type(image).is_none() {
                return Err(invalid(&format!(
                    "image {image} is not a png, jpg, gif or webp file"
                )));
            }
            let path = std::path::Path::new(image);
            if !path.is_absolute() || !path.is_file() {
                return Err(invalid(&format!(
                    "image {image} is not an absolute path to a file on this node"
                )));
            }
        }
        for (key, value) in args.provision.iter().flatten() {
            if !hrc_common::directives::KEYS.contains(&key.as_str()) {
                return Err(invalid(&format!(
                    "provision key {key} is not supported; use one of {}",
                    hrc_common::directives::KEYS.join(", ")
                )));
            }
            if !(value.is_string() || value.is_boolean() || value.is_number()) {
                return Err(invalid(&format!("provision.{key} must be a scalar")));
            }
        }
        Ok(args)
    }

    /// The seat's scope, without its lane.
    pub fn scope(&self) -> &str {
        self.session_ref
            .split_once("/lane:")
            .map_or(self.session_ref.as_str(), |(scope, _)| scope)
    }

    /// The `provision` directives, as the gate reads them.
    pub fn provision(&self) -> Option<Value> {
        self.provision.clone().map(Value::Object)
    }

    /// The caller recorded as the origin of a resume's first turn.
    pub fn with_caller(mut self, caller: Option<String>) -> Self {
        self.caller = caller.filter(|c| !c.trim().is_empty());
        self
    }

    pub fn is_resume(&self) -> bool {
        self.continuation == Some(Continuation::Resume)
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn run(self, owner: &dyn OwnerCall) -> Result<Value, DispatchFailure> {
        self.start(owner).map_err(|e| match e {
            Refusal::Hrc(e) => e.into(),
            Refusal::Partial(f) => f,
        })
    }

    /// The runtime intent, resolved for this seat with its overrides.
    fn intent(&self, owner: &dyn OwnerCall) -> Result<Value, HrcError> {
        let mut resolve = json!({"runMode":"task","interactive":true,"preferredMode":"headless"});
        if self.cwd.is_none() && self.project_root.is_none() {
            resolve["scopeRef"] = json!(self.scope());
        } else {
            // The declaration route refuses cwd beside scopeRef: place first.
            let mut place = json!({"scopeRef":self.scope(),"runMode":"task",
                "projectOrigin":"explicit","taskWorktreeAssociation":"strict"});
            if let Some(cwd) = &self.cwd {
                place["cwd"] = json!(cwd);
            }
            if let Some(root) = &self.project_root {
                place["projectRoot"] = json!(root);
            }
            let placed = owner::post(owner, "/v1/placements/resolve", &place)?;
            for key in ["agentId", "agentRoot", "projectId", "projectRoot", "cwd"] {
                if let Some(v) = placed.get(key).filter(|v| !v.is_null()) {
                    resolve[key] = v.clone();
                }
            }
            if let Some(cwd) = &self.cwd {
                resolve["cwd"] = json!(cwd);
            }
            if let Some(root) = &self.project_root {
                resolve["projectRoot"] = json!(root);
            }
        }
        // Fresh, keyed and resume births all take their intent from this one
        // resolve, so the override reaches all three.
        if let Some(provision) = self.provision.as_ref().filter(|p| !p.is_empty()) {
            resolve["provision"] = Value::Object(provision.clone());
        }
        let resolved = owner::post(owner, "/v1/declarations/resolve", &resolve)?;
        let mut intent = resolved
            .get("intent")
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(omitted)?;
        let placement = intent
            .get_mut("placement")
            .and_then(Value::as_object_mut)
            .ok_or_else(omitted)?;
        let correlation = placement.entry("correlation").or_insert_with(|| json!({}));
        correlation
            .as_object_mut()
            .ok_or_else(omitted)?
            .insert("sessionRef".into(), json!(self.session_ref));
        if let Some(window) = &self.viewer_window {
            intent["presentation"]["viewerWindow"] = json!(window);
        }
        if self.no_viewer {
            intent["presentation"]["operator"] = json!("none");
        }
        if !self.images.is_empty() {
            intent["attachments"] = self
                .images
                .iter()
                .map(|path| json!({"kind":"file","path":path,"contentType":image_type(path)}))
                .collect();
        }
        Ok(intent)
    }

    /// The first message, with a line per image: some harnesses drop
    /// attachments, so every seat also gets the path. The phone counts photos
    /// by these lines.
    fn message(&self) -> Option<String> {
        let images = self
            .images
            .iter()
            .enumerate()
            .map(|(i, path)| format!("Image {}: {path}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        match &self.body {
            Some(body) if images.is_empty() => Some(body.clone()),
            Some(body) => Some(format!("{body}\n\n{images}")),
            None => (!images.is_empty()).then_some(images),
        }
    }

    fn restart_style(&self) -> &'static str {
        self.restart_style.unwrap_or(RestartStyle::ReusePty).wire()
    }

    fn start(self, owner: &dyn OwnerCall) -> Result<Value, Refusal> {
        // parse() refuses this already; a directly deserialized Summon must
        // not reach HRC with a seat that is not a session ref.
        if hrc_common::scope::parse_session_ref(&self.session_ref).is_err() {
            return Err(HrcError::new("invalid_input", UNQUALIFIED).into());
        }
        let intent = self.intent(owner)?;
        let message = self.message();
        if self.continuation == Some(Continuation::Resume) {
            return self.resume(owner, intent, message);
        }
        let mut intent = intent;
        let directives = intent.get("summonDirectives").cloned();
        if let Some(prompt) = &message {
            intent["initialPrompt"] = json!(prompt);
        }
        // Historical idempotency prefix is retained across the fold.
        let policy = match (self.fresh, self.confirm) {
            (true, _) => "suffix",
            (_, true) => "confirm",
            _ => "reject",
        };
        let mut request = json!({"runtimeIntent":intent,"conflictPolicy":policy,
            "summonIntent":"implicit","idempotencyKey":format!("{CLAIM_KEY_PREFIX}{}",self.request_id),
            "restartStyle":self.restart_style()});
        request[if policy == "reject" {
            "sessionRef"
        } else {
            "baseSessionRef"
        }] = json!(self.session_ref);
        if let Some(task) = &self.confirmed_task_id {
            request["confirmedTaskId"] = json!(task);
        }
        if message.is_some() {
            // The message rides the birth: the seat's first turn is its
            // priming followed by the message, as a mail-born seat's is.
            request["coldBirth"] = json!({"promptMode":"append-to-priming"});
        }
        let started = owner::post(owner, "/v1/runtimes/start", &request)?;
        // HRC delivers nothing when this start found the runtime live. An
        // identical repeat delivered on its first call; any other undelivered
        // start is reported, never retried as a turn: a later repeat could
        // not tell that turn from a duplicate.
        if message.is_some()
            && started["initialPrompt"]["delivered"] != true
            && started["claim"]["replayed"] != true
        {
            return Err(Refusal::Partial(DispatchFailure {
                code: "initial_message_undelivered".into(),
                message:
                    "seat started; its message was not delivered (send it with prae seat send)"
                        .into(),
                details: json!({"partial":true,"claimResult":started}),
            }));
        }
        Ok(start_answer(started, directives)?)
    }

    /// As `hrc resume --no-attach`: the resume route only mints the successor
    /// that inherits the conversation; a turn (with a message) or a start runs it.
    fn resume(
        &self,
        owner: &dyn OwnerCall,
        mut intent: Value,
        message: Option<String>,
    ) -> Result<Value, Refusal> {
        let key = format!("{RESUME_KEY_PREFIX}{}", self.request_id);
        let mut request = json!({"sessionRef":self.session_ref,"idempotencyKey":key});
        if let Some(prior) = &self.prior_host_session_id {
            request["priorHostSessionId"] = json!(prior);
        }
        if self.prior {
            request["prior"] = json!(true);
        }
        if let Some(prompt) = &message {
            intent["initialPrompt"] = json!(prompt);
        }
        request["intent"] = intent.clone();
        let resumed = owner::post(owner, "/v1/sessions/resume-continuation", &request)?;
        let host = text(&resumed["hostSessionId"]).ok_or_else(omitted)?;
        let generation = resumed["generation"].as_i64().ok_or_else(omitted)?;
        let replayed = resumed["replayed"].as_bool().unwrap_or(false);
        let run = match &message {
            Some(prompt) => {
                let origin = match &self.caller {
                    Some(actor) => {
                        json!({"actor":actor,"kind":"agent","causationRef":self.request_id})
                    }
                    None => {
                        json!({"actor":"system:hrc-kernel","kind":"system","causationRef":self.request_id})
                    }
                };
                owner::post(
                    owner,
                    "/v1/turns",
                    &json!({
                        "hostSessionId": host,
                        "prompt": prompt,
                        "idempotencyKey": key,
                        "fences": {
                            "expectedHostSessionId": host,
                            "expectedGeneration": generation,
                        },
                        "runtimeIntent": intent,
                        "allowStaleGeneration": true,
                        "origin": origin,
                    }),
                )
            }
            None => owner::post(
                owner,
                "/v1/runtimes/start",
                &json!({
                    "hostSessionId": host,
                    "intent": intent,
                    "restartStyle": if replayed { "reuse_pty" } else { self.restart_style() },
                    "allowStaleGeneration": true,
                }),
            ),
        };
        let runtime = run.map_err(|e| {
            Refusal::Partial(DispatchFailure {
                code: e.code.clone(),
                message: "continuation resumed; the successor was not started".into(),
                details: json!({"partial":true,"resumeResult":resumed,"startError":e.message,
                    "hrc_code":e.code,"detail":e.detail}),
            })
        })?;
        if message.is_some()
            && runtime["replayed"] == true
            && (runtime["status"] == "failed" || runtime["outcome"] == "failed")
        {
            return Err(Refusal::Partial(failed_resume_run(resumed, runtime)));
        }
        Ok(resume_answer(
            &self.session_ref,
            &host,
            replayed,
            resumed,
            runtime,
        )?)
    }
}

/// Shape a plain, fresh, or confirm summon's `/v1/runtimes/start` response into
/// the public `seat.summon` answer. Shared by `Summon::start` and receipt lookup.
pub fn start_answer(started: Value, directives: Option<Value>) -> Result<Value, HrcError> {
    let string = |v: &Value| text(v).ok_or_else(omitted);
    let mut answer = json!({
        "session_ref": string(&started["claim"]["sessionRef"])?,
        "host_session_id": string(&started["hostSessionId"])?,
        "runtime_id": string(&started["runtimeId"])?,
        "status": string(&started["status"])?,
        "replayed": started["claim"]["replayed"].as_bool().ok_or_else(omitted)?,
        "hrc": started,
    });
    if let Some(directives) = directives {
        answer["summon_directives"] = directives;
    }
    Ok(answer)
}

/// Shape a resumed seat's `resume-continuation` + runtime/turn responses into
/// the public `seat.summon` answer. Shared by `Summon::resume` and receipt lookup.
pub fn resume_answer(
    session_ref: &str,
    host: &str,
    replayed: bool,
    mut resumed: Value,
    runtime: Value,
) -> Result<Value, HrcError> {
    let runtime_id = text(&runtime["runtimeId"])
        .or_else(|| text(&resumed["runtimeId"]))
        .ok_or_else(omitted)?;
    let status = text(&runtime["status"])
        .or_else(|| text(&resumed["status"]))
        .ok_or_else(omitted)?;
    resumed["runtime"] = runtime;
    Ok(json!({
        "session_ref": session_ref,
        "host_session_id": host,
        "runtime_id": runtime_id,
        "status": status,
        "replayed": replayed,
        "hrc": resumed,
    }))
}

/// Failure shape when a replayed resume's first turn failed (T-18580). Shared
/// by `Summon::resume` and receipt lookup.
pub fn failed_resume_run(resumed: Value, runtime: Value) -> DispatchFailure {
    let code = text(&runtime["error"]["code"]).unwrap_or_else(|| "runtime_unavailable".into());
    let start_error =
        text(&runtime["error"]["message"]).unwrap_or_else(|| "replayed start run failed".into());
    DispatchFailure {
        code: code.clone(),
        message: "continuation resumed; the successor was not started".into(),
        details: json!({
            "partial": true,
            "replayed": true,
            "resumeResult": resumed,
            "startError": start_error,
            "hrc_code": code,
            "run": runtime,
        }),
    }
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn omitted() -> HrcError {
    HrcError::new(
        "hrc_response_invalid",
        "HRC omitted required summon response fields",
    )
}

enum Refusal {
    Hrc(HrcError),
    /// A refusal after a committed effect, carrying what was done.
    Partial(DispatchFailure),
}
impl From<HrcError> for Refusal {
    fn from(e: HrcError) -> Self {
        Self::Hrc(e)
    }
}

#[cfg(test)]
mod provision {
    use serde_json::json;
    fn parse(provision: serde_json::Value) -> Result<super::Summon, String> {
        super::Summon::parse(json!({"session_ref":"agent:a:project:p:task:t/lane:main","request_id":"id","provision":provision}))
            .map_err(|e| e.message)
    }
    #[test]
    fn refuses_keys_resolve_would_drop_and_non_scalars() {
        assert!(
            parse(json!({"model":"fable","presentation":true,"reasoning_effort":"high"})).is_ok()
        );
        for bad in [
            json!({"yolo":true}),
            json!({"sandbox":"x"}),
            json!({"bogus":"x"}),
            json!({"model":{"x":1}}),
            json!({"model":null}),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
        assert!(parse(json!("model=fable")).is_err());
    }
}

#[cfg(test)]
mod shapes {
    use serde_json::json;
    fn parse(args: serde_json::Value) -> Result<super::Summon, String> {
        super::Summon::parse(args).map_err(|e| e.message)
    }
    #[test]
    fn accepts_any_canonical_seat_and_lane_and_refuses_conflicts() {
        for session in [
            "agent:a:project:p:task:t/lane:main",
            "agent:a:project:p/lane:main",
            "agent:a:project:p:task:t/lane:review",
        ] {
            assert!(
                parse(json!({"session_ref":session,"request_id":"id"})).is_ok(),
                "{session}"
            );
        }
        for session in [
            "agent:a:project:p:task:t",
            "agent:a:project:p:task:/lane:main",
            "x/lane:main",
        ] {
            assert!(
                parse(json!({"session_ref":session,"request_id":"id"})).is_err(),
                "{session}"
            );
        }
        let seat = "agent:a:project:p:task:t/lane:main";
        for args in [
            json!({"continuation":"fresh"}),
            json!({"continuation":"fresh","fresh":true}),
            json!({"continuation":"fresh","confirm":true}),
            json!({"continuation":"fresh","confirm":true,"confirmed_task_id":"t-nova"}),
        ] {
            let mut full = args.clone();
            full["session_ref"] = json!(seat);
            full["request_id"] = json!("id");
            assert!(parse(full).is_ok(), "{args}");
        }
        for (args, refusal) in [
            (
                json!({"fresh":true,"continuation":"resume"}),
                "fresh and continuation \"resume\" are mutually exclusive",
            ),
            (
                json!({"confirm":true,"continuation":"resume"}),
                "confirm excludes fresh and continuation \"resume\"",
            ),
            (
                json!({"continuation":"resume","prior":true,"prior_host_session_id":"h"}),
                "prior and prior_host_session_id conflict",
            ),
            (
                json!({"prior":true}),
                "prior and prior_host_session_id need continuation \"resume\"",
            ),
            (
                json!({"continuation":"fresh","prior":true}),
                "prior and prior_host_session_id need continuation \"resume\"",
            ),
            (
                json!({"continuation":"fresh","prior_host_session_id":"h"}),
                "prior and prior_host_session_id need continuation \"resume\"",
            ),
            (
                json!({"confirm":true,"fresh":true}),
                "confirm excludes fresh and continuation \"resume\"",
            ),
            (
                json!({"continuation":"fresh","confirm":true,"fresh":true}),
                "confirm excludes fresh and continuation \"resume\"",
            ),
            (
                json!({"confirmed_task_id":"t-nova"}),
                "confirmed_task_id needs confirm",
            ),
            (json!({"body":"  "}), "body must not be empty"),
            (
                json!({"body":"b","images":["/tmp/x.txt"]}),
                "image /tmp/x.txt is not a png, jpg, gif or webp file",
            ),
            (
                json!({"body":"b","images":["rel.png"]}),
                "image rel.png is not an absolute path to a file on this node",
            ),
            (json!({"continuation":"bogus"}), ""),
            (json!({"conflictPolicy":"suffix"}), ""),
        ] {
            let mut full = args.clone();
            full["session_ref"] = json!(seat);
            full["request_id"] = json!("id");
            let error = parse(full).err().expect("refused");
            assert!(error.contains(refusal), "{args}: {error}");
        }
    }
}
