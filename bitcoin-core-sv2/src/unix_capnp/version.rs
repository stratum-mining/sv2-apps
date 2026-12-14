//! Working out which Bitcoin Core major version serves an IPC socket.

use crate::runtime_api::{BitcoinCoreSv2Error, BitcoinCoreVersion};
use bitcoin_capnp_types::{
    capnp::{self, ErrorKind},
    capnp_rpc::{RpcSystem, rpc_twoparty_capnp, twoparty},
    init_capnp::init::Client as InitIpcClient,
};
use bitcoin_capnp_types_v32 as bitcoin_capnp_types;
use std::{path::Path, time::Duration};
use tokio::net::UnixStream;
use tokio_util::{compat::*, sync::CancellationToken};
use tracing::info;

/// Asks the Bitcoin Core node serving `bitcoin_core_unix_socket_path` for its major version, over
/// a connection of its own that is closed before returning.
///
/// The `Init` interface only ever gained methods between v30.x and v32.x, so one schema can ask
/// every supported node, and a method the node does not implement is itself an answer:
/// - `makeRpc` exists from v32.x on, where the `getnetworkinfo` RPC tells the version;
/// - without it, `makeMining @3` exists on v31.x and not on v30.x.
///
/// A node older than v30.x cannot be told apart from v30.x this way, and is reported as v30.x.
///
/// A v32.x node that is still starting refuses RPCs, so it is asked again every
/// [`RPC_WARMUP_RETRY_INTERVAL`] until it answers. One whose `-rpcwhitelist` keeps `getnetworkinfo`
/// from the empty user name the request is made with never tells its version, which is an error.
///
/// Every request gives way to `cancellation_token`, so a peer that stops answering cannot hold the
/// caller.
pub async fn detect_version(
    bitcoin_core_unix_socket_path: &Path,
    cancellation_token: &CancellationToken,
) -> Result<BitcoinCoreVersion, BitcoinCoreSv2Error> {
    let stream = UnixStream::connect(bitcoin_core_unix_socket_path)
        .await
        .map_err(|e| {
            BitcoinCoreSv2Error::CannotConnectToUnixSocket(
                bitcoin_core_unix_socket_path.into(),
                e.to_string(),
            )
        })?;
    let (reader, writer) = stream.into_split();
    let rpc_network = Box::new(twoparty::VatNetwork::new(
        reader.compat(),
        writer.compat_write(),
        rpc_twoparty_capnp::Side::Client,
        Default::default(),
    ));
    let mut rpc_system = RpcSystem::new(rpc_network, None);
    let init: InitIpcClient = rpc_system.bootstrap(rpc_twoparty_capnp::Side::Server);

    // The connection is driven from here rather than from a task of its own, so that it is closed
    // by the time this returns, however it returns.
    let major = cancellation_token
        .run_until_cancelled(async {
            tokio::select! {
                major = ask_major(init) => major,
                closed = rpc_system => Err(closed.err().unwrap_or_else(|| {
                    capnp::Error::disconnected("Bitcoin Core closed the connection".into())
                })),
            }
        })
        .await;

    let major = major
        .ok_or(BitcoinCoreSv2Error::VersionDetectionCancelled)?
        .map_err(|e| BitcoinCoreSv2Error::VersionDetection {
            details: e.to_string(),
        })?;
    u8::try_from(major)
        .ok()
        .and_then(|major| BitcoinCoreVersion::try_from(major).ok())
        .ok_or(BitcoinCoreSv2Error::UnsupportedVersion { major })
        .inspect(|version| info!("Bitcoin Core v{} detected over IPC", version.as_major()))
}

/// The node's major version, read as described on [`detect_version`].
async fn ask_major(init: InitIpcClient) -> Result<u64, capnp::Error> {
    let construct_response = init.construct_request().send().promise.await?;
    let thread_response = construct_response
        .get()?
        .get_thread_map()?
        .make_thread_request()
        .send()
        .promise
        .await?;
    let thread = thread_response.get()?.get_result()?;

    let mut make_rpc_request = init.make_rpc_request();
    make_rpc_request
        .get()
        .get_context()?
        .set_thread(thread.clone());
    let rpc = match make_rpc_request.send().promise.await {
        Ok(response) => response.get()?.get_result()?,
        Err(e) if e.kind == ErrorKind::Unimplemented => {
            // v31.x answers this one only once its chainstate is loaded.
            info!("Bitcoin Core is older than v32, asking for its Mining interface");
            let mut make_mining_request = init.make_mining_request();
            make_mining_request.get().get_context()?.set_thread(thread);
            return match make_mining_request.send().promise.await {
                Ok(_) => Ok(31),
                Err(e) if e.kind == ErrorKind::Unimplemented => Ok(30),
                Err(e) => Err(e),
            };
        }
        Err(e) => return Err(e),
    };

    let mut warming_up = false;
    loop {
        let mut execute_rpc_request = rpc.execute_rpc_request();
        let mut params = execute_rpc_request.get();
        params.reborrow().get_context()?.set_thread(thread.clone());
        // JSON-RPC 2.0, so that an error comes back in the reply instead of as an exception.
        params.set_request(r#"{"jsonrpc":"2.0","id":0,"method":"getnetworkinfo","params":[]}"#);
        params.set_uri("/");
        params.set_user("");
        let response = execute_rpc_request.send().promise.await?;
        let reply = response.get()?.get_result()?.as_bytes();

        match major_from_networkinfo(reply) {
            NetworkInfo::Major(major) => return Ok(major),
            NetworkInfo::WarmingUp => {
                if !warming_up {
                    info!(
                        "Bitcoin Core is still starting, asking for its version until it answers"
                    );
                    warming_up = true;
                }
                tokio::time::sleep(RPC_WARMUP_RETRY_INTERVAL).await
            }
            NetworkInfo::Untold => {
                return Err(capnp::Error::failed(format!(
                    "getnetworkinfo did not tell the version (does -rpcwhitelist allow it to the \
                     empty user name?): {}",
                    String::from_utf8_lossy(reply)
                )));
            }
        }
    }
}

/// How long to wait before asking a node that is still starting again.
const RPC_WARMUP_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Bitcoin Core's `RPC_IN_WARMUP` error code, answered to every RPC until the node has started.
const RPC_IN_WARMUP: i64 = -28;

/// What a `getnetworkinfo` reply says about the node's version.
#[derive(Debug, PartialEq)]
enum NetworkInfo {
    Major(u64),
    /// The node is still starting, and will answer later.
    WarmingUp,
    /// Anything else, such as the empty reply to a method `-rpcwhitelist` does not allow.
    Untold,
}

/// Reads a `getnetworkinfo` reply, whose `version` is `10000 * major + 100 * minor + build`.
fn major_from_networkinfo(reply: &[u8]) -> NetworkInfo {
    let reply = serde_json::from_slice::<serde_json::Value>(reply).unwrap_or_default();
    match reply["result"]["version"].as_u64() {
        Some(version) => NetworkInfo::Major(version / 10_000),
        None if reply["error"]["code"] == RPC_IN_WARMUP => NetworkInfo::WarmingUp,
        None => NetworkInfo::Untold,
    }
}

#[cfg(test)]
mod tests {
    use super::{NetworkInfo, major_from_networkinfo};

    #[test]
    fn major_is_read_from_a_networkinfo_reply() {
        let reply = br#"{"jsonrpc":"2.0","result":{"version":320100,"subversion":"/Satoshi:32.1.0/"},"id":0}"#;
        assert_eq!(major_from_networkinfo(reply), NetworkInfo::Major(32));
        assert_eq!(
            major_from_networkinfo(
                br#"{"jsonrpc":"2.0","error":{"code":-28,"message":"Loading block index"},"id":0}"#
            ),
            NetworkInfo::WarmingUp
        );
        for untold in [&b"{}"[..], b"null", br#"{"error":{"code":-32601},"id":0}"#] {
            assert_eq!(major_from_networkinfo(untold), NetworkInfo::Untold);
        }
    }
}
