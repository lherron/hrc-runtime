// Routes this daemon no longer serves. A request for one keeps its own name in
// the metrics. Every served route has a row in placement/federation/seat_ops.rs.
const RETIRED: &[(&str, &str)] = &[
    ("POST", "/v1/broker-sessions/open"),
    ("POST", "/v1/in-flight-input"),
    ("GET", "/v1/federation/peers"),
    ("POST", "/v1/messages/wait"),
    ("POST", "/v1/messages/watch"),
];
