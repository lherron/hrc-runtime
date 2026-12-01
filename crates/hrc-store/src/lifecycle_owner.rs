//! Process and broker ownership, read from durable runtime state.
use serde_json::Value;

/// Someone other than HRC starts and stops the runtime's process.
pub fn external_lifecycle(state: &Value) -> bool {
    state["lifecycleOwner"] == "external"
        || state["participant"]["lifecycleOwner"] == "externally-owned"
}

/// Participant brokers are outside ordinary broker reattachment. The
/// historical owner marker also keeps retired launch rows out of that path.
pub fn participant_served(state: &Value) -> bool {
    external_lifecycle(state) || historical_participant(state)
}

/// A retained runtime from the retired HRC participant launch path.
pub fn historical_participant(state: &Value) -> bool {
    state["participant"]["lifecycleOwner"] == "hrc-launched"
}
