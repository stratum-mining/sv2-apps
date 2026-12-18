//! SV1 client monitoring types
//!
//! These types are specific to SV1 protocol client connections.
//! Used by Translator Proxy (tProxy) that accepts SV1 miner connections.

use crate::sync::SharedLock;
use std::{net::IpAddr, sync::Arc};

#[cfg(feature = "asic-rs-telemetry")]
pub use super::miner_telemetry::{MinerTelemetry, MinerTelemetryStatus};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Information about a single SV1 client connection
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Sv1ClientInfo {
    pub client_id: usize,
    pub channel_id: Option<u32>,
    #[schema(value_type = String)]
    pub connection_ip: IpAddr,
    #[cfg(feature = "asic-rs-telemetry")]
    /// Miner management IP used for matched telemetry, if discovery found one.
    #[schema(value_type = Option<String>)]
    pub management_ip: Option<IpAddr>,
    pub sv1_username: String,
    pub sv1_worker_name: String,
    pub target_hex: String,
    pub hashrate: Option<f32>,
    pub stable_hashrate: bool,
    pub extranonce1_hex: String,
    pub extranonce2_len: usize,
    pub version_rolling_mask: Option<String>,
    pub version_rolling_min_bit: Option<u32>,
    /// Latest difficulty the miner suggested with `mining.suggest_difficulty`.
    pub suggested_difficulty: Option<f64>,
    #[cfg(feature = "asic-rs-telemetry")]
    /// Latest telemetry fetched from the matched miner management interface.
    pub miner_telemetry: Option<MinerTelemetry>,
    #[cfg(feature = "asic-rs-telemetry")]
    /// Current discovery and fetch status for miner telemetry matching.
    pub miner_telemetry_status: Option<MinerTelemetryStatus>,
}

/// Aggregate information about SV1 client connections
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Sv1ClientsSummary {
    pub total_clients: usize,
    pub total_hashrate: f32,
}

/// Trait for monitoring SV1 client connections
pub trait Sv1ClientsMonitoring: Send + Sync {
    /// Get all SV1 clients
    fn get_sv1_clients(&self) -> Vec<Sv1ClientInfo>;

    /// Get a single SV1 client by client_id
    ///
    /// Default implementation does O(n) scan. Override for O(1) lookup
    /// if your implementation uses a HashMap internally.
    fn get_sv1_client_by_id(&self, client_id: usize) -> Option<Sv1ClientInfo> {
        self.get_sv1_clients()
            .into_iter()
            .find(|c| c.client_id == client_id)
    }

    /// Get summary of SV1 clients
    fn get_sv1_clients_summary(&self) -> Sv1ClientsSummary {
        let clients = self.get_sv1_clients();

        Sv1ClientsSummary {
            total_clients: clients.len(),
            total_hashrate: clients.iter().filter_map(|c| c.hashrate).sum(),
        }
    }
}

// An application that outlives its components hands the monitoring server this in place of one of
// them, and puts the current one in it. While there is none it reports no clients.
impl<S: Sv1ClientsMonitoring> Sv1ClientsMonitoring for SharedLock<Option<Arc<S>>> {
    fn get_sv1_clients(&self) -> Vec<Sv1ClientInfo> {
        let source = self.get().ok().flatten();
        source.map(|s| s.get_sv1_clients()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_sv1_client_info(id: usize, hashrate: Option<f32>) -> Sv1ClientInfo {
        Sv1ClientInfo {
            client_id: id,
            channel_id: Some(id as u32),
            connection_ip: format!("192.0.2.{}", id)
                .parse()
                .expect("test IP address must be valid"),
            #[cfg(feature = "asic-rs-telemetry")]
            management_ip: None,
            sv1_username: format!("account.worker-{}", id),
            sv1_worker_name: format!("worker-{}", id),
            target_hex: "00ff".into(),
            hashrate,
            stable_hashrate: false,
            extranonce1_hex: "aabb".into(),
            extranonce2_len: 8,
            version_rolling_mask: Some("ffffffff".into()),
            version_rolling_min_bit: Some(0),
            suggested_difficulty: None,
            #[cfg(feature = "asic-rs-telemetry")]
            miner_telemetry: None,
            #[cfg(feature = "asic-rs-telemetry")]
            miner_telemetry_status: None,
        }
    }

    struct MockSv1Clients(Vec<Sv1ClientInfo>);
    impl Sv1ClientsMonitoring for MockSv1Clients {
        fn get_sv1_clients(&self) -> Vec<Sv1ClientInfo> {
            self.0.clone()
        }
    }

    #[test]
    fn sv1_get_client_by_id_found() {
        let monitor = MockSv1Clients(vec![
            create_sv1_client_info(1, Some(10.0)),
            create_sv1_client_info(2, Some(20.0)),
        ]);
        let found = monitor.get_sv1_client_by_id(2);
        assert!(found.is_some());
        assert_eq!(found.unwrap().client_id, 2);
    }

    #[test]
    fn sv1_get_client_by_id_not_found() {
        let monitor = MockSv1Clients(vec![create_sv1_client_info(1, Some(10.0))]);
        assert!(monitor.get_sv1_client_by_id(999).is_none());
    }

    #[test]
    fn sv1_summary_empty() {
        let monitor = MockSv1Clients(vec![]);
        let summary = monitor.get_sv1_clients_summary();
        assert_eq!(summary.total_clients, 0);
        assert_eq!(summary.total_hashrate, 0.0);
    }

    #[test]
    fn sv1_summary_skips_none_hashrate() {
        let monitor = MockSv1Clients(vec![
            create_sv1_client_info(1, Some(100.0)),
            create_sv1_client_info(2, None),
            create_sv1_client_info(3, Some(50.0)),
        ]);
        let summary = monitor.get_sv1_clients_summary();
        assert_eq!(summary.total_clients, 3);
        assert_eq!(summary.total_hashrate, 150.0);
    }
}
