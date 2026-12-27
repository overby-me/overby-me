//! `src/libsystemd/sd-network/network-util.c`, as far as it is about the network as a whole.

use sd_basic::string_table;

use crate::sd_network::{
    sd_network_get_address_state, sd_network_get_carrier_state, sd_network_get_online_state,
};

string_table! {
    pub enum LinkOnlineState {
        Offline = "offline",
        Partial = "partial",
        Online = "online",
    }
}

/// Without systemd-networkd there is nothing to tell, which means yes.
pub fn network_is_online() -> bool {
    let state = sd_network_get_online_state()
        .ok()
        .and_then(|s| LinkOnlineState::from_string(&s));
    if let Some(state) = state {
        return state >= LinkOnlineState::Partial;
    }
    let (Ok(carrier_state), Ok(address_state)) = (
        sd_network_get_carrier_state(),
        sd_network_get_address_state(),
    ) else {
        return true;
    };
    matches!(carrier_state.as_str(), "degraded-carrier" | "carrier")
        && matches!(address_state.as_str(), "routable" | "degraded")
}
