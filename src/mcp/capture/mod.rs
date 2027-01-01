//! Building PostHog events from what a request carried, and sending them.

pub(crate) mod client_capabilities;
mod context;
mod delivery;
mod failure;
mod input_required;
mod outgoing;
mod response;
mod response_size;

pub(crate) use context::{
    host_options, host_properties, ClientIdentity, EventContext, ServerIdentity,
};
pub(crate) use delivery::Delivery;
pub(crate) use failure::Failure;
pub(crate) use input_required::{AskedInput, InputChoices};
pub(crate) use outgoing::OutgoingEvent;
pub(crate) use response::captured_response;
pub(crate) use response_size::response_bytes;
