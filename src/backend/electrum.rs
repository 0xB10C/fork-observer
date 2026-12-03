use super::{Capabilities, HeaderFetchType, Node, NodeInfo};
use crate::error::FetchError;
use crate::types::{ChainTip, ChainTipStatus};
use async_trait::async_trait;
use corepc_client::bitcoin::blockdata::block::Header;
use corepc_client::bitcoin::{BlockHash, Transaction};
use electrum_client::{
    Client as ElectrumClient, ConfigBuilder as ElectrumClientConfigBuilder, ElectrumApi,
};
use std::sync::OnceLock;
use std::time::Duration;

pub struct Electrum {
    info: NodeInfo,
    url: String,
    client: OnceLock<ElectrumClient>,
}

impl Electrum {
    pub fn new(info: NodeInfo, url: String) -> Self {
        Electrum {
            info,
            url,
            client: OnceLock::new(),
        }
    }

    /// The connection to the server, opened on first use. Failing to connect
    /// is returned to the caller rather than retried here: the node task tries
    /// again at the next poll, the same way it does for every other backend.
    fn get_client(&self) -> Result<&ElectrumClient, FetchError> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }

        let config = ElectrumClientConfigBuilder::new()
            .timeout(Some(Duration::from_secs(10)))
            .retry(2)
            .validate_domain(false)
            .build();
        let client = ElectrumClient::from_config(&self.url, config)?;
        log::info!(
            "Connected to Electrum server {} ({})",
            self.info.name,
            self.url
        );
        // A call racing with this one may have set the client first, which
        // only means dropping the one opened here.
        let _ = self.client.set(client);
        Ok(self.client.get().expect("the client was just set"))
    }
}

#[async_trait]
impl Node for Electrum {
    fn info(&self) -> NodeInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            header_fetch_type: HeaderFetchType::Height,
            batch_header_fetch: true,
            partial_nonactive_headers: false,
        }
    }

    fn rpc_url(&self) -> String {
        "not used".to_string()
    }

    async fn version(&self) -> Result<String, FetchError> {
        let client = self.get_client()?;
        let response = client.server_features()?;
        Ok(response.server_version)
    }

    async fn block_header_hash(&self, _hash: &BlockHash) -> Result<Header, FetchError> {
        // hm, no lookup via BlockHash possible I think?
        return Err(FetchError::DataError(
            "block_header not implemented".to_string(),
        ));
    }

    async fn block_header_height(&self, height: u64) -> Result<Header, FetchError> {
        let client = self.get_client()?;
        let header = client.block_header(height as usize)?;
        Ok(header)
    }

    async fn block_hash(&self, height: u64) -> Result<BlockHash, FetchError> {
        let client = self.get_client()?;
        let header = client.block_header(height as usize)?;
        Ok(header.block_hash())
    }

    async fn tips(&self) -> Result<Vec<ChainTip>, FetchError> {
        let client = self.get_client()?;

        // Check if we got a header notification since we checked last time.
        let mut last_header_notification = None;
        loop {
            match client.block_headers_pop() {
                Ok(option) => match option {
                    Some(notification) => last_header_notification = Some(notification),
                    None => break,
                },
                Err(e) => {
                    log::debug!("could not pop block header notification: {}", e);
                    break;
                }
            }
        }
        if let Some(notification) = last_header_notification {
            return Ok(vec![ChainTip {
                height: notification.height as u64,
                hash: notification.header.block_hash().to_string(),
                branchlen: 0,
                status: ChainTipStatus::Active,
            }]);
        }

        // We don't keep state here about the last block. To return the chain tip
        // we can subscribe again as this will return the tip. This works,
        // but it would probably nicer if we'd keep the last header around to avoid
        // the roundtrip here.
        match client.block_headers_subscribe() {
            Ok(response) => Ok(vec![ChainTip {
                height: response.height as u64,
                hash: response.header.block_hash().to_string(),
                branchlen: 0,
                status: ChainTipStatus::Active,
            }]),
            Err(e) => {
                log::warn!("block headers subscribe error, {:?}", e);
                Err(FetchError::ElectrumClient(e))
            }
        }
    }

    async fn coinbase(&self, hash: &BlockHash, height: u64) -> Result<Transaction, FetchError> {
        // We can't fetch the coinbase transaction by block hash (not supported by the electrum protocol).
        // However, we can fetch the block by height and compare the hash to the expected hash. If these
        // match (they only match if the block is on the active chain), then we can fetch the coinbase by
        // height too.

        let hash_electrum = self.block_hash(height).await?;

        if *hash == hash_electrum {
            let client = self.get_client()?;
            let txid = client.txid_from_pos(height as usize, /*coinbase*/ 0)?;
            return Ok(client.transaction_get(&txid)?);
        }

        return Err(FetchError::DataError(
            "Could not fetch coinbase from non-active chain. Not supported by Electrum."
                .to_string(),
        ));
    }

    async fn block(&self, _hash: &BlockHash) -> Result<Vec<u8>, FetchError> {
        // The Electrum protocol has no way to fetch a full block by its hash.
        Err(FetchError::DataError(
            "Fetching full blocks by hash is not supported by Electrum.".to_string(),
        ))
    }

    async fn batch_header_fetch(
        &self,
        start_height: u64,
        count: u64,
    ) -> Result<Vec<Header>, FetchError> {
        let client = self.get_client()?;
        Ok(client
            .block_headers(start_height as usize, count as usize)?
            .headers)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_chain;
    use super::*;
    use corepc_client::bitcoin::consensus::serialize;
    use corepc_client::bitcoin::hashes::Hash as _;
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    /// What the fake server answers a request with. A failure is a protocol
    /// error rather than a dropped connection: the client answers a dropped
    /// connection by sleeping and reconnecting, for seconds.
    enum Answer {
        Result(Value),
        Error(&'static str),
        /// Notifications of new headers, as `(height, header)`, sent ahead of
        /// the result.
        Notifying(Vec<(u64, Header)>, Value),
    }

    /// A fake Electrum server: newline separated JSON-RPC over TCP.
    struct FakeServer {
        url: String,
        requests: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl FakeServer {
        /// The methods asked for and their parameters, in order. The version
        /// negotiation every connection starts with is left out.
        fn requests(&self) -> Vec<(String, Value)> {
            self.requests.lock().expect("the lock").clone()
        }
    }

    fn serve<H>(handler: H) -> FakeServer
    where
        H: Fn(&str, &Value) -> Answer + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
        let url = format!("tcp://{}", listener.local_addr().expect("the address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let thread_requests = requests.clone();
        // One connection at a time is all a test makes. The thread ends with
        // the test process.
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("a connection");
                let reader = BufReader::new(stream.try_clone().expect("a second handle"));
                for line in reader.lines() {
                    let line = match line {
                        Ok(line) => line,
                        Err(_) => break,
                    };
                    let request: Value = serde_json::from_str(&line).expect("a JSON-RPC request");
                    let method = request["method"].as_str().expect("a method");
                    let answer = if method == "server.version" {
                        Answer::Result(json!(["fake 1.0", "1.4"]))
                    } else {
                        thread_requests
                            .lock()
                            .expect("the lock")
                            .push((method.to_string(), request["params"].clone()));
                        handler(method, &request["params"])
                    };
                    // The client takes any "error" key for an error, a null
                    // one too, so a result comes without.
                    let result = |result: Value| json!({"id": request["id"], "result": result});
                    let lines = match answer {
                        Answer::Result(value) => vec![result(value)],
                        Answer::Error(message) => vec![json!({
                            "id": request["id"],
                            "error": {"code": 1, "message": message},
                        })],
                        Answer::Notifying(notifications, value) => notifications
                            .iter()
                            .map(|(height, header)| {
                                json!({
                                    "method": "blockchain.headers.subscribe",
                                    "params": [tip(*height, header)],
                                })
                            })
                            .chain(std::iter::once(result(value)))
                            .collect(),
                    };
                    for line in lines {
                        let _ = writeln!(stream, "{}", line);
                    }
                }
            }
        });

        FakeServer { url, requests }
    }

    fn node_for(url: &str) -> Electrum {
        Electrum::new(
            NodeInfo {
                id: 3,
                name: "electrum".to_string(),
                description: String::new(),
                implementation: "electrum".to_string(),
            },
            url.to_string(),
        )
    }

    fn header_hex(header: &Header) -> String {
        hex::encode(serialize(header))
    }

    // A tip the way blockchain.headers.subscribe reports it.
    fn tip(height: u64, header: &Header) -> Value {
        json!({"height": height, "hex": header_hex(header)})
    }

    // The single tip the backend reports: Electrum only knows the active chain.
    fn active_tip(height: u64, header: &Header) -> Vec<ChainTip> {
        vec![ChainTip {
            height,
            hash: header.block_hash().to_string(),
            branchlen: 0,
            status: ChainTipStatus::Active,
        }]
    }

    #[tokio::test]
    async fn a_server_that_cant_be_reached_is_an_error() {
        // Nothing listens on this port.
        let node = node_for("tcp://127.0.0.1:1");

        assert!(matches!(
            node.tips().await,
            Err(FetchError::ElectrumClient(_))
        ));
    }

    #[tokio::test]
    async fn the_version_is_the_one_the_server_reports() {
        let server = serve(|method, _| match method {
            "server.features" => Answer::Result(json!({
                "server_version": "ElectrumX 1.16.0",
                "genesis_hash": "00".repeat(32),
                "protocol_min": "1.4",
                "protocol_max": "1.4",
            })),
            _ => Answer::Error("unexpected"),
        });
        let node = node_for(&server.url);

        assert_eq!(
            node.version().await.expect("the version"),
            "ElectrumX 1.16.0"
        );
        assert_eq!(node.info().name, "electrum");
        assert_eq!(node.rpc_url(), "not used");
    }

    #[tokio::test]
    async fn headers_are_fetched_by_height_and_in_batches() {
        let capabilities = node_for("tcp://127.0.0.1:1").capabilities();
        assert_eq!(capabilities.header_fetch_type, HeaderFetchType::Height);
        assert!(capabilities.batch_header_fetch);
        assert!(!capabilities.partial_nonactive_headers);

        let chain = test_chain::chain(6);
        let served = chain.clone();
        let server = serve(move |method, params| {
            let start = params[0].as_u64().expect("a height") as usize;
            match method {
                "blockchain.block.header" => Answer::Result(json!(header_hex(&served[start]))),
                "blockchain.block.headers" => {
                    let count = params[1].as_u64().expect("a count") as usize;
                    let headers: Vec<String> = served[start..start + count]
                        .iter()
                        .map(header_hex)
                        .collect();
                    Answer::Result(json!({"count": count, "hex": headers.concat(), "max": 2016}))
                }
                _ => Answer::Error("unexpected"),
            }
        });
        let node = node_for(&server.url);

        assert_eq!(
            node.block_header_height(2).await.expect("the header"),
            chain[2]
        );
        assert_eq!(
            node.block_hash(4).await.expect("the hash"),
            chain[4].block_hash()
        );
        assert_eq!(
            node.batch_header_fetch(1, 3).await.expect("the headers"),
            chain[1..4]
        );
        assert_eq!(
            server.requests(),
            [
                ("blockchain.block.header".to_string(), json!([2])),
                ("blockchain.block.header".to_string(), json!([4])),
                ("blockchain.block.headers".to_string(), json!([1, 3])),
            ]
        );
    }

    #[tokio::test]
    async fn the_tip_is_the_newest_notification_or_else_subscribed_for() {
        let chain = test_chain::chain(5);
        let served = chain.clone();
        let subscriptions = Mutex::new(0);
        let server = serve(move |method, _| match method {
            "blockchain.headers.subscribe" => {
                let mut subscriptions = subscriptions.lock().expect("the lock");
                *subscriptions += 1;
                if *subscriptions == 1 {
                    // Two blocks arrive right after the first answer.
                    Answer::Notifying(vec![(3, served[3]), (4, served[4])], tip(2, &served[2]))
                } else {
                    Answer::Result(tip(4, &served[4]))
                }
            }
            _ => Answer::Error("unexpected"),
        });
        let node = node_for(&server.url);

        assert_eq!(
            node.tips().await.expect("the tip"),
            active_tip(2, &chain[2])
        );
        assert_eq!(server.requests().len(), 1);

        // Both notifications are consumed and the newer one is the tip. That
        // takes no request.
        assert_eq!(
            node.tips().await.expect("the tip"),
            active_tip(4, &chain[4])
        );
        assert_eq!(server.requests().len(), 1);

        // Without a notification the tip has to be asked for again.
        assert_eq!(
            node.tips().await.expect("the tip"),
            active_tip(4, &chain[4])
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn the_coinbase_of_an_active_block_is_fetched_by_height() {
        let block = test_chain::block_with_a_coinbase();
        let served = block.clone();
        let server = serve(move |method, _| match method {
            "blockchain.block.header" => Answer::Result(json!(header_hex(&served.header))),
            "blockchain.transaction.id_from_pos" => {
                Answer::Result(json!(served.txdata[0].compute_txid()))
            }
            "blockchain.transaction.get" => {
                Answer::Result(json!(hex::encode(serialize(&served.txdata[0]))))
            }
            _ => Answer::Error("unexpected"),
        });
        let node = node_for(&server.url);

        assert_eq!(
            node.coinbase(&block.block_hash(), 7)
                .await
                .expect("the coinbase"),
            block.txdata[0]
        );
        // The first transaction of the block at that height.
        assert_eq!(
            server.requests()[1],
            (
                "blockchain.transaction.id_from_pos".to_string(),
                json!([7, 0])
            )
        );
    }

    #[tokio::test]
    async fn the_coinbase_of_a_stale_block_cant_be_fetched() {
        let header = test_chain::block_with_a_coinbase().header;
        let server = serve(move |method, _| match method {
            "blockchain.block.header" => Answer::Result(json!(header_hex(&header))),
            _ => Answer::Error("unexpected"),
        });
        let node = node_for(&server.url);

        // The server has another block at that height.
        assert!(matches!(
            node.coinbase(&BlockHash::all_zeros(), 7).await,
            Err(FetchError::DataError(_))
        ));
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn nothing_can_be_fetched_by_hash() {
        // Nothing here makes a request.
        let node = node_for("tcp://127.0.0.1:1");

        assert!(matches!(
            node.block_header_hash(&BlockHash::all_zeros()).await,
            Err(FetchError::DataError(_))
        ));
        assert!(matches!(
            node.block(&BlockHash::all_zeros()).await,
            Err(FetchError::DataError(_))
        ));
    }

    #[tokio::test]
    async fn an_error_from_the_server_is_an_error() {
        let server = serve(|_, _| Answer::Error("nope"));
        let node = node_for(&server.url);

        let error = node.version().await.expect_err("an error");
        assert!(matches!(error, FetchError::ElectrumClient(_)));
        assert!(
            error.to_string().contains("nope"),
            "unexpected message: {}",
            error
        );
        assert!(matches!(
            node.block_header_height(1).await,
            Err(FetchError::ElectrumClient(_))
        ));
        assert!(matches!(
            node.block_hash(1).await,
            Err(FetchError::ElectrumClient(_))
        ));
        assert!(matches!(
            node.tips().await,
            Err(FetchError::ElectrumClient(_))
        ));
        assert!(matches!(
            node.batch_header_fetch(0, 2).await,
            Err(FetchError::ElectrumClient(_))
        ));
        assert!(matches!(
            node.coinbase(&BlockHash::all_zeros(), 1).await,
            Err(FetchError::ElectrumClient(_))
        ));
    }
}
