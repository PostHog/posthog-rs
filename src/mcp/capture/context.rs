//! What every MCP event carries: its session, the person it acts for, and the
//! client and server it describes.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::constants::LEGACY_OPTION_PROPERTIES;
use crate::mcp::bounds::{bounded_entries, bounded_payload, bounded_text, truncate};
use crate::mcp::contract::limits::MAX_NAME_LENGTH;
use crate::mcp::contract::properties as key;
use crate::mcp::identity::Identity;
use crate::mcp::privacy::TextPass;
use crate::mcp::session::{recognize, ClientRow, ClientSignals, Session};
use crate::RequestContext;

const MCP_PREFIX: &str = "$mcp_";
const PERSON_CONTROLS: [&str; 4] = [key::SET, "$set_once", "$unset", key::GROUPS];

/// The host's properties an MCP event may carry: none MCP, identity or a
/// capture option sets, each value redacted and bounded as a payload's, in
/// name order.
pub(crate) fn host_properties(host: &RequestContext) -> Map<String, Value> {
    let mut kept: Vec<(&String, &Value)> = host
        .properties
        .iter()
        .filter(|(name, _)| {
            !name.starts_with(MCP_PREFIX)
                && !PERSON_CONTROLS.contains(&name.as_str())
                && !is_legacy_option(name)
        })
        .collect();
    kept.sort_unstable_by_key(|(name, _)| *name);
    bounded_entries(kept.into_iter(), TextPass::Name)
}

/// The host's capture options, a legacy option property such as
/// `$process_person_profile` read as its option; one set as an option wins.
pub(crate) fn host_options(host: &RequestContext) -> Map<String, Value> {
    let mut options: Map<String, Value> = host
        .options
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    for (property, option) in LEGACY_OPTION_PROPERTIES {
        if let Some(value) = host
            .properties
            .get(*property)
            .filter(|value| !value.is_null())
        {
            options
                .entry(option.to_string())
                .or_insert_with(|| value.clone());
        }
    }
    options
}

fn is_legacy_option(name: &str) -> bool {
    LEGACY_OPTION_PROPERTIES
        .iter()
        .any(|(property, _)| *property == name)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientIdentity {
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) protocol_version: Option<String>,
    pub(crate) user_agent: Option<String>,
    pub(crate) vendor: Option<String>,
}

impl ClientIdentity {
    /// The row of the client conversation table this client matches.
    pub(crate) fn recognized_row(&self) -> Option<&'static ClientRow> {
        recognize(ClientSignals {
            user_agent: self.user_agent.as_deref(),
            client_name: self.name.as_deref(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ServerIdentity {
    pub(crate) name: Option<String>,
    pub(crate) version: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct EventContext {
    pub(crate) timestamp: DateTime<Utc>,
    pub(crate) session: Session,
    pub(crate) conversation_id: Option<String>,
    pub(crate) identity: Option<Identity>,
    pub(crate) client: ClientIdentity,
    pub(crate) server: ServerIdentity,
    pub(crate) server_build: Option<String>,
    /// The tokens the request's own `_meta` declared, `Some(vec![])` when it
    /// declared none and `None` when it carried no declaration.
    pub(crate) client_capabilities: Option<Vec<String>>,
    /// The host's request context, which events carry where MCP sets nothing.
    /// Built by `host_properties`, so a call holds only what capture keeps.
    pub(crate) host_properties: Map<String, Value>,
    /// Capture options the host set for the request's events.
    pub(crate) options: Map<String, Value>,
}

impl EventContext {
    pub(crate) fn distinct_id(&self) -> &str {
        match &self.identity {
            Some(identity) => &identity.distinct_id,
            None => &self.session.id,
        }
    }

    pub(crate) fn properties(&self) -> Map<String, Value> {
        let mut properties = Map::new();
        properties.insert(
            key::SESSION_ID.to_string(),
            Value::from(self.session.id.as_str()),
        );
        properties.insert(
            key::SESSION_SOURCE.to_string(),
            Value::from(self.session.source.as_str()),
        );
        insert_text(
            &mut properties,
            key::CONVERSATION_ID,
            self.conversation_id.as_deref(),
        );
        self.insert_client(&mut properties);
        self.insert_server(&mut properties);
        self.insert_person(&mut properties);
        properties
    }

    fn insert_client(&self, properties: &mut Map<String, Value>) {
        let client = &self.client;
        insert_name(properties, key::CLIENT_NAME, client.name.as_deref());
        insert_name(properties, key::CLIENT_VERSION, client.version.as_deref());
        insert_name(
            properties,
            key::PROTOCOL_VERSION,
            client.protocol_version.as_deref(),
        );
        insert_header(
            properties,
            key::CLIENT_USER_AGENT,
            client.user_agent.as_deref(),
        );
        insert_header(properties, key::VENDOR_CLIENT, client.vendor.as_deref());
    }

    fn insert_server(&self, properties: &mut Map<String, Value>) {
        let server = &self.server;
        insert_name(properties, key::SERVER_NAME, server.name.as_deref());
        insert_name(properties, key::SERVER_VERSION, server.version.as_deref());
        insert_text(properties, key::SERVER_BUILD, self.server_build.as_deref());
    }

    fn insert_person(&self, properties: &mut Map<String, Value>) {
        let Some(identity) = &self.identity else {
            return;
        };
        if !identity.properties.is_empty() {
            let set = Value::Object(identity.properties.clone());
            properties.insert(key::SET.to_string(), bounded_payload(&set, TextPass::Name));
        }
        if !identity.groups.is_empty() {
            let groups = identity
                .groups
                .iter()
                .map(|(group_type, group_key)| {
                    (
                        truncate(group_type, MAX_NAME_LENGTH),
                        Value::from(truncate(group_key, MAX_NAME_LENGTH)),
                    )
                })
                .collect();
            properties.insert(key::GROUPS.to_string(), Value::Object(groups));
        }
    }
}

fn insert_text(properties: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    if let Some(text) = value.filter(|text| !text.is_empty()) {
        properties.insert(key.to_string(), Value::from(text));
    }
}

fn insert_name(properties: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    let bounded = value.map(|text| truncate(text, MAX_NAME_LENGTH));
    insert_text(properties, key, bounded.as_deref());
}

fn insert_header(properties: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    let bounded = value.map(|text| bounded_text(text, MAX_NAME_LENGTH, TextPass::Name));
    insert_text(properties, key, bounded.as_deref());
}
