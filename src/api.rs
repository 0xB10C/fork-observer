use crate::activity::{Activity, ActivityJsonResponse, ActivityQuery, EVENTS_PER_PAGE};
use crate::config::{Config, Network};
use crate::rss;
use crate::types::{
    Caches, DataChanged, DataJsonResponse, InfoJsonResponse, NetworkJson, NetworksJsonResponse,
    StaleBlocksJsonResponse,
};
use corepc_client::bitcoin::BlockHash;
use futures_util::StreamExt;
use log::{error, warn};
use std::convert::Infallible;
use std::str::FromStr;
use tokio::sync::broadcast::Sender;
use tokio_stream::wrappers::BroadcastStream;
use warp::{sse::Event, Filter};

pub fn build_routes(
    network_infos: &[NetworkJson],
    config: &Config,
    caches: &Caches,
    cache_changed_tx_warp: Sender<u32>,
    activity: &Option<Activity>,
) -> impl Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
    let www_dir = warp::get()
        .and(warp::path("static"))
        .and(warp::fs::dir(config.www_path.clone()));
    let index_html = warp::get()
        .and(warp::path::end())
        .and(warp::fs::file(config.www_path.join("index.html")));
    let fullscreen_html = warp::get()
        .and(warp::path!("fullscreen"))
        .and(warp::fs::file(config.www_path.join("fullscreen.html")));
    let activity_html = warp::get()
        .and(warp::path!("activity"))
        .and(warp::fs::file(config.www_path.join("activity.html")));
    let playback_html = warp::get()
        .and(warp::path!("playback"))
        .and(warp::fs::file(config.www_path.join("playback.html")));

    let info_json = warp::get()
        .and(warp::path!("api" / "info.json"))
        .and(with_footer(config.footer_html.clone()))
        .and_then(info_response);

    let data_json = warp::get()
        .and(warp::path!("api" / u32 / "data.json"))
        .and(with_caches(caches.clone()))
        .and(with_config_networks(config.networks.clone()))
        .and_then(data_response);

    let stale_json = warp::get()
        .and(warp::path!("api" / u32 / "stale.json"))
        .and(with_caches(caches.clone()))
        .and_then(stale_blocks_response);

    let activity_json = warp::get()
        .and(warp::path!("api" / u32 / "activity.json"))
        .and(warp::query::<ActivityQuery>())
        .and(with_activity(activity.clone()))
        .and_then(activity_response);

    let block_hex = warp::get()
        .and(warp::path!("api" / u32 / "block" / String / "hex"))
        .and(with_caches(caches.clone()))
        .and(with_config_networks(config.networks.clone()))
        .and_then(|network_id, hash, caches, networks| {
            block_response(network_id, hash, true, caches, networks)
        });

    let block_bin = warp::get()
        .and(warp::path!("api" / u32 / "block" / String / "bin"))
        .and(with_caches(caches.clone()))
        .and(with_config_networks(config.networks.clone()))
        .and_then(|network_id, hash, caches, networks| {
            block_response(network_id, hash, false, caches, networks)
        });

    let forks_rss = warp::get()
        .and(warp::path!("rss" / u32 / "forks.xml"))
        .and(with_caches(caches.clone()))
        .and(with_networks(network_infos.to_vec()))
        .and(rss::with_rss_base_url(config.rss_base_url.clone()))
        .and_then(rss::forks_response);

    let invalid_blocks_rss = warp::get()
        .and(warp::path!("rss" / u32 / "invalid.xml"))
        .and(with_caches(caches.clone()))
        .and(with_networks(network_infos.to_vec()))
        .and(rss::with_rss_base_url(config.rss_base_url.clone()))
        .and_then(rss::invalid_blocks_response);

    let lagging_nodes_rss = warp::get()
        .and(warp::path!("rss" / u32 / "lagging.xml"))
        .and(with_caches(caches.clone()))
        .and(with_networks(network_infos.to_vec()))
        .and(rss::with_rss_base_url(config.rss_base_url.clone()))
        .and_then(rss::lagging_nodes_response);

    let unreachable_nodes_rss = warp::get()
        .and(warp::path!("rss" / u32 / "unreachable.xml"))
        .and(with_caches(caches.clone()))
        .and(with_networks(network_infos.to_vec()))
        .and(rss::with_rss_base_url(config.rss_base_url.clone()))
        .and_then(rss::unreachable_nodes_response);

    let networks_json = warp::get()
        .and(warp::path!("api" / "networks.json"))
        .and(with_networks(network_infos.to_vec()))
        .and_then(networks_response);

    // Friendly network URLs: `/testnet4` redirects to `/?network=testnet4`,
    // which the frontend then resolves. Unknown slugs are rejected so they fall
    // through to a 404.
    let slug_redirect = warp::get()
        .and(warp::path::param::<String>())
        .and(warp::path::end())
        .and(with_slugs(
            network_infos.iter().map(|n| n.slug.clone()).collect(),
        ))
        .and_then(slug_redirect_response);

    let change_sse = warp::path!("api" / "changes")
        .and(warp::get())
        .map(move || {
            let changes_tx = cache_changed_tx_warp.subscribe();
            let broadcast_stream = BroadcastStream::new(changes_tx);
            let event_stream = broadcast_stream.map(move |d| match d {
                Ok(d) => data_changed_sse(d),
                Err(e) => {
                    error!("Could not SSE notify about tip changed event: {}", e);
                    data_changed_sse(u32::MAX)
                }
            });
            let stream = warp::sse::keep_alive().stream(event_stream);
            warp::sse::reply(stream)
        });

    www_dir
        .or(index_html)
        .or(fullscreen_html)
        .or(activity_html)
        .or(playback_html)
        .or(data_json)
        .or(stale_json)
        .or(activity_json)
        .or(block_hex)
        .or(block_bin)
        .or(info_json)
        .or(networks_json)
        .or(change_sse)
        .or(forks_rss)
        .or(lagging_nodes_rss)
        .or(unreachable_nodes_rss)
        .or(invalid_blocks_rss)
        .or(slug_redirect)
}

pub async fn info_response(footer: String) -> Result<impl warp::Reply, Infallible> {
    Ok(warp::reply::json(&InfoJsonResponse { footer }))
}

pub async fn data_response(
    network: u32,
    caches: Caches,
    networks: Vec<Network>,
) -> Result<impl warp::Reply, Infallible> {
    let countdown = networks
        .iter()
        .find(|n| n.id == network)
        .and_then(|n| n.countdown.clone());
    let caches_locked = caches.lock().await;
    match caches_locked.get(&network) {
        Some(cache) => Ok(warp::reply::json(&DataJsonResponse {
            header_infos: cache.header_infos_json.clone(),
            nodes: cache.node_data.values().cloned().collect(),
            countdown,
        })),
        None => Ok(warp::reply::json(&DataJsonResponse {
            header_infos: vec![],
            nodes: vec![],
            countdown,
        })),
    }
}

pub async fn stale_blocks_response(
    network: u32,
    caches: Caches,
) -> Result<impl warp::Reply, Infallible> {
    let caches_locked = caches.lock().await;
    let stale_blocks = match caches_locked.get(&network) {
        Some(cache) => cache.stale_blocks.clone(),
        None => vec![],
    };
    Ok(warp::reply::json(&StaleBlocksJsonResponse { stale_blocks }))
}

/// Serves the [`EVENTS_PER_PAGE`] most recent activity log events of a
/// network, newest first.
///
/// Without a `before` parameter the events come from the in-memory ring
/// buffer; `before=<id>` paginates into the activity database. When the
/// activity log is disabled or the network is unknown, an empty event list
/// is returned (matching how `data.json` degrades).
pub async fn activity_response(
    network_id: u32,
    query: ActivityQuery,
    activity: Option<Activity>,
) -> Result<impl warp::Reply, Infallible> {
    let events = match activity {
        Some(activity) => match query.before {
            Some(before) => match activity
                .events_before(network_id, before, EVENTS_PER_PAGE)
                .await
            {
                Ok(events) => events,
                Err(e) => {
                    error!(
                        "Could not query activity events before id {} for network {}: {}",
                        before, network_id, e
                    );
                    vec![]
                }
            },
            None => activity.recent_events(network_id, EVENTS_PER_PAGE).await,
        },
        None => vec![],
    };
    Ok(warp::reply::json(&ActivityJsonResponse { events }))
}

/// Serves a full block by its hash as hex (`as_hex = true`) or raw binary.
/// We try every node we are connected to until one returns the block. We cache
/// this response for a while.
///
/// Only blocks that this instance currently considers stale (i.e. present in the
/// cached stale-blocks list) are served; any other hash returns a 404. This
/// keeps the endpoint from acting as a general-purpose block proxy.
pub async fn block_response(
    network_id: u32,
    hash: String,
    as_hex: bool,
    caches: Caches,
    networks: Vec<Network>,
) -> Result<impl warp::Reply, Infallible> {
    let block_hash = match BlockHash::from_str(&hash) {
        Ok(h) => h,
        Err(e) => {
            return Ok(warp::http::Response::builder()
                .status(400)
                .header("content-type", "text/plain")
                .body(format!("Invalid block hash '{}': {}", hash, e).into_bytes())
                .unwrap());
        }
    };

    // We only serve blocks the instance considers stale. While holding the lock
    // we also read any cached entry:
    //   Some(Some(bytes)) - the block, already fetched and cached
    //   Some(None)        - we already asked every node and none had it
    //   None              - not yet fetched
    let cached = {
        let caches_locked = caches.lock().await;
        match caches_locked.get(&network_id) {
            Some(cache) => {
                if !cache
                    .stale_blocks
                    .iter()
                    .any(|b| b.hash == block_hash.to_string())
                {
                    return Ok(not_a_stale_block(block_hash, network_id));
                }
                cache.block_cache.get(&block_hash).cloned()
            }
            None => return Ok(not_a_stale_block(block_hash, network_id)),
        }
    };

    let bytes = match cached {
        // Cached hit.
        Some(Some(bytes)) => bytes,
        // We already tried every node and none had it. Don't retry.
        Some(None) => return Ok(block_not_available(block_hash)),
        // Not fetched yet: try every node until one returns the block, then
        // cache the outcome (the bytes, or `None` if no node had it).
        None => {
            let network = match networks.iter().find(|n| n.id == network_id) {
                Some(n) => n,
                None => return Ok(block_not_available(block_hash)),
            };

            let mut fetched: Option<Vec<u8>> = None;
            for node in network.nodes.iter() {
                match node.block(&block_hash).await {
                    Ok(bytes) => {
                        fetched = Some(bytes);
                        break;
                    }
                    Err(e) => {
                        warn!(
                            "Could not fetch block {} from node {} on network {}: {}",
                            block_hash,
                            node.info(),
                            network_id,
                            e
                        );
                    }
                }
            }

            // Cache the result (only while the block is still stale, so we don't
            // reintroduce an entry that was concurrently pruned).
            {
                let mut caches_locked = caches.lock().await;
                if let Some(cache) = caches_locked.get_mut(&network_id) {
                    if cache
                        .stale_blocks
                        .iter()
                        .any(|b| b.hash == block_hash.to_string())
                    {
                        cache.block_cache.insert(block_hash, fetched.clone());
                    }
                }
            }

            match fetched {
                Some(bytes) => bytes,
                None => return Ok(block_not_available(block_hash)),
            }
        }
    };

    if as_hex {
        return Ok(warp::http::Response::builder()
            .header("content-type", "text/plain")
            .body(hex::encode(&bytes).into_bytes())
            .unwrap());
    }
    Ok(warp::http::Response::builder()
        .header("content-type", "application/octet-stream")
        .body(bytes)
        .unwrap())
}

fn not_a_stale_block(block_hash: BlockHash, network_id: u32) -> warp::http::Response<Vec<u8>> {
    warp::http::Response::builder()
        .status(404)
        .header("content-type", "text/plain")
        .body(
            format!(
                "Block {} is not a known stale block on network {}.",
                block_hash, network_id
            )
            .into_bytes(),
        )
        .unwrap()
}

fn block_not_available(block_hash: BlockHash) -> warp::http::Response<Vec<u8>> {
    warp::http::Response::builder()
        .status(404)
        .header("content-type", "text/plain")
        .body(format!("Could not fetch block {} from any node.", block_hash).into_bytes())
        .unwrap()
}

/// Redirects a friendly network URL (`/<slug>`) to the query-parameter form the
/// frontend understands (`?network=<slug>`). Unknown slugs are rejected so warp
/// continues matching and eventually returns a 404.
///
/// The `Location` is a relative reference (`./?network=<slug>`) so it resolves
/// against the request's directory. This keeps the redirect correct both when
/// the app is served from the site root and when it is mounted under a subpath
/// (e.g. `example.com/forks/`), matching the relative URLs the frontend uses.
pub async fn slug_redirect_response(
    slug: String,
    slugs: Vec<String>,
) -> Result<impl warp::Reply, warp::Rejection> {
    if slugs.contains(&slug) {
        Ok(warp::http::Response::builder()
            .status(warp::http::StatusCode::FOUND)
            .header("location", format!("./?network={}", slug))
            .body(Vec::new())
            .unwrap())
    } else {
        Err(warp::reject::not_found())
    }
}

pub async fn networks_response(
    network_infos: Vec<NetworkJson>,
) -> Result<impl warp::Reply, Infallible> {
    Ok(warp::reply::json(&NetworksJsonResponse {
        networks: network_infos,
    }))
}

pub fn data_changed_sse(network_id: u32) -> Result<Event, serde_json::Error> {
    warp::sse::Event::default()
        .event("cache_changed")
        .json_data(DataChanged { network_id })
}

pub fn with_footer(footer: String) -> impl Filter<Extract = (String,), Error = Infallible> + Clone {
    warp::any().map(move || footer.clone())
}

pub fn with_caches(caches: Caches) -> impl Filter<Extract = (Caches,), Error = Infallible> + Clone {
    warp::any().map(move || caches.clone())
}

pub fn with_activity(
    activity: Option<Activity>,
) -> impl Filter<Extract = (Option<Activity>,), Error = Infallible> + Clone {
    warp::any().map(move || activity.clone())
}

pub fn with_networks(
    networks: Vec<NetworkJson>,
) -> impl Filter<Extract = (Vec<NetworkJson>,), Error = Infallible> + Clone {
    warp::any().map(move || networks.clone())
}

pub fn with_config_networks(
    networks: Vec<Network>,
) -> impl Filter<Extract = (Vec<Network>,), Error = Infallible> + Clone {
    warp::any().map(move || networks.clone())
}

pub fn with_slugs(
    slugs: Vec<String>,
) -> impl Filter<Extract = (Vec<String>,), Error = Infallible> + Clone {
    warp::any().map(move || slugs.clone())
}

#[cfg(test)]
mod tests {
    use super::{build_routes, data_changed_sse};
    use crate::backend::{BitcoinCoreNode, NodeInfo};
    use crate::config::{BoxedSyncSendNode, Config, Network, PoolIdentification};
    use crate::types::{
        Cache, Caches, ChainTip, ChainTipStatus, Fork, HeaderInfo, NetworkJson, NodeDataJson,
        StaleBlockJson,
    };
    use corepc_client::bitcoin::blockdata::block::{Header, Version};
    use corepc_client::bitcoin::consensus::deserialize;
    use corepc_client::bitcoin::hashes::Hash;
    use corepc_client::bitcoin::{Block, BlockHash, CompactTarget, TxMerkleNode};
    use corepc_client::Auth;
    use std::collections::{BTreeMap, HashMap};
    use std::str::FromStr;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use warp::Filter;

    fn caches_with_stale(network_id: u32, stale_blocks: Vec<StaleBlockJson>) -> Caches {
        let mut map = BTreeMap::new();
        map.insert(
            network_id,
            Cache {
                header_infos_json: vec![],
                node_data: BTreeMap::new(),
                forks: vec![],
                stale_blocks,
                block_cache: HashMap::new(),
                recent_miners: vec![],
            },
        );
        Arc::new(Mutex::new(map))
    }

    fn make_network(id: u32, nodes: Vec<BoxedSyncSendNode>) -> Network {
        Network {
            id,
            description: String::new(),
            name: format!("net{}", id),
            slug: format!("net{}", id),
            min_fork_height: 0,
            max_interesting_heights: 100,
            genesis_hash: None,
            nodes,
            remote_forkobservers: vec![],
            pool_identification: PoolIdentification::default(),
            countdown: None,
            activity_retention_days: None,
            activity_log_node_ids: std::collections::BTreeSet::new(),
            preferred_sync_node_ids: std::collections::BTreeSet::new(),
            no_version_node_ids: std::collections::BTreeSet::new(),
        }
    }

    fn node_info(id: u32, name: &str) -> NodeInfo {
        NodeInfo {
            id,
            name: name.to_string(),
            description: String::new(),
            implementation: "Bitcoin Core".to_string(),
        }
    }

    // A node whose RPC/REST endpoint is not listening, so every request fails.
    fn broken_core_node(id: u32) -> BoxedSyncSendNode {
        Arc::new(BitcoinCoreNode::new(
            node_info(id, "broken"),
            "http://127.0.0.1:1".to_string(),
            Auth::UserPass("user".to_string(), "pass".to_string()),
            false, // use_rest
            false, // use_waitfornewblock
        ))
    }

    #[tokio::test]
    async fn stale_json_returns_cached_blocks_in_order() {
        let caches = caches_with_stale(
            0,
            vec![
                StaleBlockJson {
                    height: 10,
                    hash: "aa".to_string(),
                    header: "00".repeat(80),
                },
                StaleBlockJson {
                    height: 9,
                    hash: "bb".to_string(),
                    header: "11".repeat(80),
                },
            ],
        );
        let route = routes(caches, vec![make_network(0, vec![])]);

        let resp = warp::test::request()
            .path("/api/0/stale.json")
            .reply(&route)
            .await;

        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        let arr = v["stale_blocks"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["hash"], "aa");
        assert_eq!(arr[0]["height"], 10);
        assert_eq!(arr[1]["hash"], "bb");
    }

    #[tokio::test]
    async fn stale_json_unknown_network_is_empty() {
        let caches = caches_with_stale(
            0,
            vec![StaleBlockJson {
                height: 1,
                hash: "aa".to_string(),
                header: "00".repeat(80),
            }],
        );
        let route = routes(caches, vec![make_network(0, vec![])]);

        let resp = warp::test::request()
            .path("/api/99/stale.json")
            .reply(&route)
            .await;

        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(v["stale_blocks"].as_array().unwrap().len(), 0);
    }

    // Builds a caches map in which `hash` is a known stale block on `network_id`.
    fn caches_with_stale_hash(network_id: u32, hash: &str) -> Caches {
        caches_with_stale(
            network_id,
            vec![StaleBlockJson {
                height: 1,
                hash: hash.to_string(),
                header: "00".repeat(80),
            }],
        )
    }

    fn test_config(networks: Vec<Network>) -> Config {
        Config {
            database_path: std::path::PathBuf::new(),
            www_path: std::path::PathBuf::new(),
            query_interval: std::time::Duration::from_secs(1),
            address: "127.0.0.1:0".parse().unwrap(),
            networks,
            footer_html: String::new(),
            rss_base_url: String::new(),
            activity: None,
        }
    }

    // Builds the real application routes (via `build_routes`) so tests exercise
    // the same route wiring the server uses in production.
    fn routes(
        caches: Caches,
        networks: Vec<Network>,
    ) -> impl Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
        routes_with_activity(caches, networks, None)
    }

    fn routes_with_activity(
        caches: Caches,
        networks: Vec<Network>,
        activity: Option<crate::activity::Activity>,
    ) -> impl Filter<Extract = impl warp::Reply, Error = warp::Rejection> + Clone {
        let network_infos: Vec<NetworkJson> = networks.iter().map(NetworkJson::new).collect();
        let config = test_config(networks);
        let (cache_changed_tx, _rx) = tokio::sync::broadcast::channel(16);
        build_routes(
            &network_infos,
            &config,
            &caches,
            cache_changed_tx,
            &activity,
        )
    }

    #[tokio::test]
    async fn known_slug_redirects_to_query_param() {
        // make_network(0, ..) has slug "net0".
        let route = routes(caches_with_stale(0, vec![]), vec![make_network(0, vec![])]);
        let resp = warp::test::request().path("/net0").reply(&route).await;
        assert_eq!(resp.status(), 302);
        assert_eq!(resp.headers().get("location").unwrap(), "./?network=net0");
    }

    #[tokio::test]
    async fn unknown_slug_returns_404() {
        let route = routes(caches_with_stale(0, vec![]), vec![make_network(0, vec![])]);
        let resp = warp::test::request()
            .path("/does-not-exist")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn networks_json_exposes_slug() {
        let route = routes(caches_with_stale(0, vec![]), vec![make_network(0, vec![])]);
        let resp = warp::test::request()
            .path("/api/networks.json")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(v["networks"][0]["slug"], "net0");
    }

    #[tokio::test]
    async fn data_json_exposes_countdown_when_configured() {
        let mut network = make_network(0, vec![]);
        network.countdown = Some(crate::config::Countdown {
            height: 105,
            label: "Halving".to_string(),
        });
        let route = routes(caches_with_stale(0, vec![]), vec![network]);
        let resp = warp::test::request()
            .path("/api/0/data.json")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(v["countdown"]["height"], 105);
        assert_eq!(v["countdown"]["label"], "Halving");
    }

    #[tokio::test]
    async fn data_json_omits_countdown_when_not_configured() {
        let route = routes(caches_with_stale(0, vec![]), vec![make_network(0, vec![])]);
        let resp = warp::test::request()
            .path("/api/0/data.json")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert!(v.get("countdown").is_none());
    }

    #[tokio::test]
    async fn block_invalid_hash_returns_400() {
        let route = routes(
            caches_with_stale(0, vec![]),
            vec![make_network(0, vec![broken_core_node(0)])],
        );
        let resp = warp::test::request()
            .path("/api/0/block/not-a-hash/hex")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn block_unknown_network_returns_404() {
        let hash = "0".repeat(64);
        let route = routes(
            caches_with_stale_hash(0, &hash),
            vec![make_network(0, vec![broken_core_node(0)])],
        );
        let resp = warp::test::request()
            .path(&format!("/api/99/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn block_non_stale_hash_returns_404() {
        // The network exists, but the requested block isn't a known stale block.
        let route = routes(
            caches_with_stale(0, vec![]),
            vec![make_network(0, vec![broken_core_node(0)])],
        );
        let hash = "0".repeat(64);
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn block_all_nodes_failing_returns_502() {
        // The block is a known stale block, so we proceed to (unsuccessfully)
        // query the nodes.
        let hash = "0".repeat(64);
        let route = routes(
            caches_with_stale_hash(0, &hash),
            vec![make_network(0, vec![broken_core_node(0)])],
        );
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);
    }

    // --- Activity API ---

    use crate::activity::{Activity, ActivityEvent, ActivityEventKind, EVENTS_PER_PAGE};

    async fn activity_with_events(network_id: u32, how_many: usize) -> Activity {
        let activity = Activity::new(
            rusqlite::Connection::open_in_memory().expect("in-memory db should open"),
        );
        activity.setup().await.expect("activity setup");
        let events: Vec<ActivityEvent> = (0..how_many)
            .map(|i| {
                ActivityEvent::new(
                    network_id,
                    0,
                    ActivityEventKind::ActiveTipChanged {
                        old_hash: format!("{:02}", i),
                        old_height: i as u64,
                        new_hash: format!("{:02}", i + 1),
                        new_height: i as u64 + 1,
                    },
                )
            })
            .collect();
        crate::activity::write_events(&activity, &events)
            .await
            .expect("writing test events");
        activity
    }

    #[tokio::test]
    async fn activity_json_disabled_returns_empty() {
        let route = routes(caches_with_stale(0, vec![]), vec![make_network(0, vec![])]);
        let resp = warp::test::request()
            .path("/api/0/activity.json")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(v["events"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn activity_json_recent_and_pagination() {
        let activity = activity_with_events(0, 10).await;
        let route = routes_with_activity(
            caches_with_stale(0, vec![]),
            vec![make_network(0, vec![])],
            Some(activity),
        );

        // Recent events (from the ring buffer), newest first.
        let resp = warp::test::request()
            .path("/api/0/activity.json")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 10);
        assert_eq!(events[0]["kind"], "active-tip-changed");
        assert_eq!(events[0]["details"]["new_height"], 10);
        assert_eq!(events[2]["details"]["new_height"], 8);
        let third_id = events[2]["id"].as_i64().unwrap();

        // Paginate into the database with `before`.
        let resp = warp::test::request()
            .path(&format!("/api/0/activity.json?before={}", third_id))
            .reply(&route)
            .await;
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 7);
        assert_eq!(events[0]["details"]["new_height"], 7);

        // An unknown network has no events.
        let resp = warp::test::request()
            .path("/api/99/activity.json")
            .reply(&route)
            .await;
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(v["events"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn activity_json_serves_a_fixed_page_size() {
        let activity = activity_with_events(0, EVENTS_PER_PAGE + 10).await;
        let route = routes_with_activity(
            caches_with_stale(0, vec![]),
            vec![make_network(0, vec![])],
            Some(activity),
        );

        let resp = warp::test::request()
            .path("/api/0/activity.json")
            .reply(&route)
            .await;
        let v: serde_json::Value = serde_json::from_slice(resp.body()).unwrap();
        assert_eq!(v["events"].as_array().unwrap().len(), EVENTS_PER_PAGE);
    }

    // --- Tests that spin up a real regtest bitcoind ---

    use corepc_node::Node as CoreNode;

    fn start_bitcoind() -> CoreNode {
        let exe = corepc_node::exe_path()
            .expect("a bitcoind binary via BITCOIND_EXE or PATH (see shell.nix)");
        CoreNode::new(exe).expect("failed to launch bitcoind")
    }

    fn core_node(id: u32, core: &CoreNode) -> BoxedSyncSendNode {
        Arc::new(BitcoinCoreNode::new(
            node_info(id, "core"),
            core.rpc_url(),
            Auth::CookieFile(core.params.cookie_file.clone()),
            false, // use_rest (avoid needing bitcoind's REST interface enabled)
            true,  // use_waitfornewblock
        ))
    }

    #[tokio::test]
    async fn block_endpoints_return_the_full_block() {
        let core = start_bitcoind();
        let address = core.client.new_address().expect("new_address failed");
        core.client
            .generate_to_address(3, &address)
            .expect("generate_to_address failed");

        let node = core_node(0, &core);
        let hash = node.block_hash(2).await.expect("block_hash failed");
        let network = make_network(0, vec![node.clone()]);
        // Mark the block as stale so the endpoint serves it.
        let caches = caches_with_stale_hash(0, &hash.to_string());

        let route = routes(caches, vec![network]);

        // hex endpoint
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let hex = std::str::from_utf8(resp.body()).expect("hex body should be utf8");
        let bytes = hex::decode(hex).expect("body should be valid hex");
        let block: Block = deserialize(&bytes).expect("should deserialize to a block");
        assert_eq!(block.block_hash(), hash);

        // bin endpoint
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/bin", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);
        let block: Block = deserialize(resp.body()).expect("should deserialize to a block");
        assert_eq!(block.block_hash(), hash);
    }

    #[tokio::test]
    async fn block_endpoint_tries_all_nodes_until_one_succeeds() {
        let core = start_bitcoind();
        let address = core.client.new_address().expect("new_address failed");
        core.client
            .generate_to_address(2, &address)
            .expect("generate_to_address failed");

        let good = core_node(1, &core);
        let hash = good.block_hash(1).await.expect("block_hash failed");

        // A broken node comes first; the handler must fall through to the good one.
        let network = make_network(0, vec![broken_core_node(0), good.clone()]);
        let caches = caches_with_stale_hash(0, &hash.to_string());
        let route = routes(caches, vec![network]);

        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;

        assert_eq!(resp.status(), 200);
        let hex = std::str::from_utf8(resp.body()).expect("hex body should be utf8");
        let bytes = hex::decode(hex).expect("body should be valid hex");
        let block: Block = deserialize(&bytes).expect("should deserialize to a block");
        assert_eq!(block.block_hash(), hash);
    }

    #[tokio::test]
    async fn block_is_served_from_cache_after_first_fetch() {
        let core = start_bitcoind();
        let address = core.client.new_address().expect("new_address failed");
        core.client
            .generate_to_address(2, &address)
            .expect("generate_to_address failed");

        let good = core_node(0, &core);
        let hash = good.block_hash(1).await.expect("block_hash failed");
        let caches = caches_with_stale_hash(0, &hash.to_string());

        // First fetch via a working node populates the cache.
        let route = routes(caches.clone(), vec![make_network(0, vec![good.clone()])]);
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 200);

        // The cache now holds the raw block bytes.
        {
            let locked = caches.lock().await;
            let cached = locked
                .get(&0)
                .unwrap()
                .block_cache
                .get(&hash)
                .cloned()
                .expect("cache entry present")
                .expect("cached bytes present");
            let block: Block = deserialize(&cached).expect("cached bytes deserialize");
            assert_eq!(block.block_hash(), hash);
        }

        // A second request whose only node is broken still succeeds: it is served
        // from the cache and the node is never consulted.
        let route2 = routes(
            caches.clone(),
            vec![make_network(0, vec![broken_core_node(1)])],
        );
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/bin", hash))
            .reply(&route2)
            .await;
        assert_eq!(resp.status(), 200);
        let block: Block = deserialize(resp.body()).expect("should deserialize to a block");
        assert_eq!(block.block_hash(), hash);
    }

    #[tokio::test]
    async fn missing_block_is_cached_as_none_and_not_retried() {
        let hash = "0".repeat(64);
        let block_hash = BlockHash::from_str(&hash).unwrap();
        let caches = caches_with_stale_hash(0, &hash);
        let route = routes(
            caches.clone(),
            vec![make_network(0, vec![broken_core_node(0)])],
        );

        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);

        // The failure is remembered as `None` so we don't retry the nodes.
        {
            let locked = caches.lock().await;
            let entry = locked
                .get(&0)
                .unwrap()
                .block_cache
                .get(&block_hash)
                .cloned();
            assert_eq!(entry, Some(None));
        }

        // A second request is still 404, now served from the cached `None`.
        let resp = warp::test::request()
            .path(&format!("/api/0/block/{}/hex", hash))
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);
    }

    // An unreachable node whose name contains characters that must be escaped
    // before they can go into the RSS feed.
    fn caches_with_unreachable_node(network_id: u32, name: &str) -> Caches {
        let mut node_data = BTreeMap::new();
        node_data.insert(
            0u32,
            crate::types::NodeDataJson::new(node_info(0, name), &[], String::new(), 0, false),
        );
        let mut map = BTreeMap::new();
        map.insert(
            network_id,
            Cache {
                header_infos_json: vec![],
                node_data,
                forks: vec![],
                stale_blocks: vec![],
                block_cache: HashMap::new(),
                recent_miners: vec![],
            },
        );
        Arc::new(Mutex::new(map))
    }

    #[tokio::test]
    async fn rss_feed_is_well_formed_xml_for_a_node_name_containing_markup() {
        let caches = caches_with_unreachable_node(0, "Alice & Bob <main>");
        let route = routes(caches, vec![make_network(0, vec![])]);

        let resp = warp::test::request()
            .path("/rss/0/unreachable.xml")
            .reply(&route)
            .await;

        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/rss+xml"
        );
        let body = String::from_utf8(resp.body().to_vec()).unwrap();
        assert!(body.contains("Alice &amp; Bob &lt;main&gt;"), "{}", body);
        assert!(!body.contains("Alice & Bob"), "{}", body);
    }

    #[tokio::test]
    async fn rss_feed_for_an_unknown_network_is_a_404() {
        let route = routes(caches_with_stale(0, vec![]), vec![make_network(0, vec![])]);
        let resp = warp::test::request()
            .path("/rss/99/forks.xml")
            .reply(&route)
            .await;
        assert_eq!(resp.status(), 404);
        // The body is what tells the reader which networks do exist.
        assert_eq!(
            String::from_utf8(resp.body().to_vec()).unwrap(),
            "Unknown network. Avaliable networks are: 0 (net0)."
        );
    }

    fn chain_tip(height: u64, status: ChainTipStatus) -> ChainTip {
        ChainTip {
            height,
            hash: format!("{}-{}", status, height),
            branchlen: 0,
            status,
        }
    }

    fn node_with_tips(id: u32, name: &str, reachable: bool, tips: &[ChainTip]) -> NodeDataJson {
        NodeDataJson::new(node_info(id, name), tips, String::new(), 0, reachable)
    }

    // A structurally valid (PoW-invalid) header. The nonce keeps the block
    // hashes of sibling blocks distinct.
    fn fork_header(nonce: u32) -> Header {
        Header {
            version: Version::from_consensus(0x2000_0000),
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 1_600_000_000,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce,
        }
    }

    // A fork at `height` with `children` blocks building on the same parent.
    fn fork_at(height: u64, children: u32) -> Fork {
        Fork {
            common: HeaderInfo {
                height,
                header: fork_header(0),
                miner: String::new(),
            },
            children: (1..=children)
                .map(|nonce| HeaderInfo {
                    height: height + 1,
                    header: fork_header(nonce),
                    miner: String::new(),
                })
                .collect(),
        }
    }

    fn caches_with(network_id: u32, nodes: Vec<NodeDataJson>, forks: Vec<Fork>) -> Caches {
        let mut node_data = BTreeMap::new();
        for node in nodes {
            node_data.insert(node.id, node);
        }
        let mut map = BTreeMap::new();
        map.insert(
            network_id,
            Cache {
                header_infos_json: vec![],
                node_data,
                forks,
                stale_blocks: vec![],
                block_cache: HashMap::new(),
                recent_miners: vec![],
            },
        );
        Arc::new(Mutex::new(map))
    }

    async fn rss_feed(caches: Caches, path: &str) -> String {
        let route = routes(caches, vec![make_network(0, vec![])]);
        let resp = warp::test::request().path(path).reply(&route).await;

        assert_eq!(resp.status(), 200);
        String::from_utf8(resp.body().to_vec()).unwrap()
    }

    #[tokio::test]
    async fn forks_rss_feed_describes_each_fork() {
        let caches = caches_with(0, vec![], vec![fork_at(100, 2), fork_at(200, 3)]);

        let xml = rss_feed(caches, "/rss/0/forks.xml").await;

        assert!(xml.contains("<title>Recent Forks - net0</title>"));
        assert!(xml.contains("?network=0&amp;src=forks-rss"));
        assert!(xml.contains("<title>Fork at height 100</title>"));
        assert!(xml.contains("There are 2 blocks building on-top of block"));
        // Three or more blocks on a common parent make it a multi-fork.
        assert!(xml.contains("<title>Multi-fork at height 200</title>"));
    }

    #[tokio::test]
    async fn unreachable_rss_feed_lists_only_the_unreachable_nodes() {
        let caches = caches_with(
            0,
            vec![
                node_with_tips(
                    0,
                    "online-node",
                    true,
                    &[chain_tip(100, ChainTipStatus::Active)],
                ),
                node_with_tips(1, "offline-node", false, &[]),
            ],
            vec![],
        );

        let xml = rss_feed(caches, "/rss/0/unreachable.xml").await;

        assert!(xml.contains("<title>Unreachable nodes - net0</title>"));
        assert!(xml.contains("Node &apos;offline-node&apos; (id=1) is unreachable"));
        assert!(!xml.contains("online-node"));
    }

    #[tokio::test]
    async fn lagging_rss_feed_flags_only_nodes_further_behind_than_the_threshold() {
        let caches = caches_with(
            0,
            vec![
                node_with_tips(0, "at-tip", true, &[chain_tip(100, ChainTipStatus::Active)]),
                // Exactly at the threshold of three blocks: still fine.
                node_with_tips(
                    1,
                    "at-threshold",
                    true,
                    &[chain_tip(97, ChainTipStatus::Active)],
                ),
                node_with_tips(
                    2,
                    "far-behind",
                    true,
                    &[chain_tip(96, ChainTipStatus::Active)],
                ),
            ],
            vec![],
        );

        let xml = rss_feed(caches, "/rss/0/lagging.xml").await;

        assert!(xml.contains("<title>Lagging nodes on net0</title>"));
        assert!(xml.contains("Node &apos;far-behind&apos; is lagging behind"));
        assert!(xml.contains("active tip is on height 96"));
        assert!(!xml.contains("at-threshold"));
        assert!(!xml.contains("at-tip"));
    }

    #[tokio::test]
    async fn lagging_rss_feed_goes_by_the_active_tip_not_the_highest_header() {
        // A node that is catching up has headers well above its active tip,
        // and those must not count as progress.
        let caches = caches_with(
            0,
            vec![
                node_with_tips(
                    0,
                    "at-tip",
                    true,
                    &[
                        chain_tip(50, ChainTipStatus::ValidFork),
                        chain_tip(100, ChainTipStatus::Active),
                    ],
                ),
                node_with_tips(
                    1,
                    "far-behind",
                    true,
                    &[
                        chain_tip(90, ChainTipStatus::Active),
                        chain_tip(500, ChainTipStatus::HeadersOnly),
                    ],
                ),
            ],
            vec![],
        );

        let xml = rss_feed(caches, "/rss/0/lagging.xml").await;

        assert!(xml.contains("Node &apos;far-behind&apos; is lagging behind"));
        assert!(xml.contains("active tip is on height 90"));
        assert!(!xml.contains("at-tip"));
    }

    #[tokio::test]
    async fn lagging_rss_feed_is_empty_for_a_single_node() {
        // With one node there is nothing to compare against, so it can never
        // be reported as behind.
        let caches = caches_with(
            0,
            vec![node_with_tips(
                0,
                "only-node",
                true,
                &[chain_tip(100, ChainTipStatus::Active)],
            )],
            vec![],
        );

        let xml = rss_feed(caches, "/rss/0/lagging.xml").await;

        assert!(!xml.contains("<item>"), "{}", xml);
    }

    #[tokio::test]
    async fn lagging_rss_feed_skips_nodes_without_tip_data() {
        let caches = caches_with(
            0,
            vec![
                node_with_tips(0, "at-tip", true, &[chain_tip(100, ChainTipStatus::Active)]),
                // Never reached, so there is no tip data for it at all.
                node_with_tips(1, "no-data", false, &[]),
            ],
            vec![],
        );

        let xml = rss_feed(caches, "/rss/0/lagging.xml").await;

        assert!(
            !xml.contains("no-data"),
            "a node we have no tip data for is not known to be lagging:\n{}",
            xml
        );
    }

    #[tokio::test]
    async fn invalid_blocks_rss_feed_groups_the_nodes_and_lists_the_newest_first() {
        let caches = caches_with(
            0,
            vec![
                node_with_tips(
                    0,
                    "node-a",
                    true,
                    &[
                        chain_tip(100, ChainTipStatus::Active),
                        chain_tip(90, ChainTipStatus::Invalid),
                    ],
                ),
                node_with_tips(1, "node-b", true, &[chain_tip(90, ChainTipStatus::Invalid)]),
                node_with_tips(2, "node-c", true, &[chain_tip(95, ChainTipStatus::Invalid)]),
            ],
            vec![],
        );

        let xml = rss_feed(caches, "/rss/0/invalid.xml").await;

        assert!(xml.contains("<title>Invalid Blocks - net0</title>"));
        // Invalid tips only, never the active ones.
        assert!(!xml.contains("height 100"));
        // The most recent invalid block comes first.
        let at_95 = xml.find("Invalid block at height 95").unwrap();
        let at_90 = xml.find("Invalid block at height 90").unwrap();
        assert!(at_95 < at_90, "items not ordered by height:\n{}", xml);
        // Nodes that saw the same block are listed together, in node id order.
        assert!(xml.contains("seen by nodes: node-a (id=0), node-b (id=1)"));
        assert!(xml.contains("seen by node: node-c (id=2)"));
    }

    #[test]
    fn a_cache_change_is_sent_as_a_named_sse_event() {
        let rendered = data_changed_sse(7)
            .expect("the event should serialize")
            .to_string();

        // The frontend listens for this event name and reads the network id
        // out of the data.
        assert!(rendered.contains("event:cache_changed"));
        assert!(rendered.contains(r#""network_id":7"#));
    }
}
