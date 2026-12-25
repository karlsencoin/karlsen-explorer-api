//! Minimal karlsend gRPC client.
//!
//! karlsend exposes a single bidirectional `MessageStream`; every call here opens
//! its own stream on a shared HTTP/2 channel, sends one request, reads one reply
//! and closes the stream. The request side stays open until the reply arrives,
//! because the node may drop a stream whose request side has already ended.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint};

#[allow(clippy::all, clippy::pedantic)]
pub mod proto {
    tonic::include_proto!("protowire");
}

use proto::{
    karlsend_request::Payload as Req, karlsend_response::Payload as Resp, rpc_client::RpcClient,
    GetBalanceByAddressRequestMessage, GetBalancesByAddressesRequestMessage,
    GetBlockDagInfoRequestMessage, GetBlockDagInfoResponseMessage, GetBlockRequestMessage,
    GetBlocksRequestMessage, GetBlocksResponseMessage, GetCoinSupplyRequestMessage,
    GetCoinSupplyResponseMessage, GetCurrentBlockColorRequestMessage, GetInfoRequestMessage,
    GetInfoResponseMessage, GetMempoolEntriesRequestMessage, GetUtxosByAddressesRequestMessage,
    KarlsendRequest, NotifyBlockAddedRequestMessage, RpcBalancesByAddressesEntry, RpcBlock,
    RpcMempoolEntry, RpcNotifyCommand, RpcUtxosByAddressesEntry,
};

#[derive(Debug, thiserror::Error)]
pub enum NodeError {
    #[error("invalid node url")]
    InvalidUrl,
    #[error("node call timed out")]
    Timeout,
    #[error("node transport error: {0}")]
    Transport(#[from] tonic::Status),
    #[error("node closed the stream without a reply")]
    NoReply,
    #[error("node replied with an unexpected message")]
    UnexpectedReply,
    /// The node answered with an RPC error (for example utxoindex disabled).
    #[error("node error: {0}")]
    Rpc(String),
}

/// Largest node reply read by default. Blocks with many transactions exceed tonic's
/// 4 MiB default.
const MAX_REPLY_BYTES: usize = 64 * 1024 * 1024;

/// Largest UTXO set read for the paged UTXO list: about 235 bytes per entry, so some
/// 1.1 million UTXOs. The set is held in memory, so this also bounds RAM use. The
/// WoolyPooly address outgrew `MAX_REPLY_BYTES` (some 285,000 UTXOs) in December 2026,
/// and every page of its list answered 503.
const MAX_UTXO_SET_BYTES: usize = 256 * 1024 * 1024;

/// A set of that size takes longer than an ordinary call; still below nginx's 30 s.
const UTXO_SET_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Clone)]
pub struct NodeClient {
    client: RpcClient<Channel>,
    timeout: Duration,
}

fn utxo_request(addresses: &[String]) -> Req {
    Req::GetUtxosByAddressesRequest(GetUtxosByAddressesRequestMessage {
        addresses: addresses.to_vec(),
    })
}

impl NodeClient {
    /// Creates a lazily connecting client; nothing is dialled until the first call,
    /// so the API starts even while the node is down.
    pub fn new(url: &str, timeout: Duration) -> Result<Self, NodeError> {
        let channel = Endpoint::from_shared(url.to_string())
            .map_err(|_| NodeError::InvalidUrl)?
            .connect_timeout(Duration::from_secs(2))
            .tcp_nodelay(true)
            .connect_lazy();
        Ok(Self {
            client: RpcClient::new(channel).max_decoding_message_size(MAX_REPLY_BYTES),
            timeout,
        })
    }

    async fn call(&self, payload: Req) -> Result<Resp, NodeError> {
        self.call_with_timeout(payload, self.timeout).await
    }

    async fn call_with_timeout(&self, payload: Req, limit: Duration) -> Result<Resp, NodeError> {
        Self::call_on(self.client.clone(), payload, limit).await
    }

    async fn call_on(
        mut client: RpcClient<Channel>,
        payload: Req,
        limit: Duration,
    ) -> Result<Resp, NodeError> {
        let fut = async move {
            let (tx, rx) = mpsc::channel(1);
            tx.send(KarlsendRequest {
                id: 1,
                payload: Some(payload),
            })
            .await
            .map_err(|_| NodeError::NoReply)?;
            let mut replies = client
                .message_stream(ReceiverStream::new(rx))
                .await?
                .into_inner();
            let reply = replies.message().await?.ok_or(NodeError::NoReply)?;
            // Keep the request side open until the reply has been read.
            drop(tx);
            reply.payload.ok_or(NodeError::UnexpectedReply)
        };
        tokio::time::timeout(limit, fut)
            .await
            .map_err(|_| NodeError::Timeout)?
    }

    /// Returns the block if the node has its body. `Ok(None)` means the node does not
    /// know the block, or only has its header (pruned); the caller then falls back to
    /// the database.
    pub async fn get_block(
        &self,
        hash: &str,
        include_transactions: bool,
    ) -> Result<Option<RpcBlock>, NodeError> {
        let reply = self
            .call(Req::GetBlockRequest(GetBlockRequestMessage {
                hash: hash.to_string(),
                include_transactions,
            }))
            .await?;
        let Resp::GetBlockResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        if r.error.is_some() {
            return Ok(None);
        }
        Ok(r.block
            .filter(|b| b.verbose_data.as_ref().is_some_and(|v| !v.is_header_only)))
    }

    /// Blocks from `low_hash` towards the tip (`getBlocks`). Legacy allowed this
    /// call 60 s, longer than the per-call node timeout.
    pub async fn get_blocks(
        &self,
        low_hash: &str,
        include_blocks: bool,
        include_transactions: bool,
        limit: Duration,
    ) -> Result<GetBlocksResponseMessage, NodeError> {
        let reply = self
            .call_with_timeout(
                Req::GetBlocksRequest(GetBlocksRequestMessage {
                    low_hash: low_hash.to_string(),
                    include_blocks,
                    include_transactions,
                }),
                limit,
            )
            .await?;
        let Resp::GetBlocksResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        if let Some(e) = r.error {
            return Err(NodeError::Rpc(e.message));
        }
        Ok(r)
    }

    /// Transactions waiting in the node's mempool (orphans excluded).
    pub async fn get_mempool_entries(&self) -> Result<Vec<RpcMempoolEntry>, NodeError> {
        let reply = self
            .call(Req::GetMempoolEntriesRequest(
                GetMempoolEntriesRequestMessage {
                    include_orphan_pool: false,
                    filter_transaction_pool: false,
                },
            ))
            .await?;
        let Resp::GetMempoolEntriesResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        if let Some(e) = r.error {
            return Err(NodeError::Rpc(e.message));
        }
        Ok(r.entries)
    }

    pub async fn get_block_dag_info(&self) -> Result<GetBlockDagInfoResponseMessage, NodeError> {
        match self
            .call(Req::GetBlockDagInfoRequest(
                GetBlockDagInfoRequestMessage {},
            ))
            .await?
        {
            Resp::GetBlockDagInfoResponse(r) => match r.error {
                Some(e) => Err(NodeError::Rpc(e.message)),
                None => Ok(r),
            },
            _ => Err(NodeError::UnexpectedReply),
        }
    }

    pub async fn get_coin_supply(&self) -> Result<GetCoinSupplyResponseMessage, NodeError> {
        match self
            .call(Req::GetCoinSupplyRequest(GetCoinSupplyRequestMessage {}))
            .await?
        {
            Resp::GetCoinSupplyResponse(r) => match r.error {
                Some(e) => Err(NodeError::Rpc(e.message)),
                None => Ok(r),
            },
            _ => Err(NodeError::UnexpectedReply),
        }
    }

    pub async fn get_info(&self) -> Result<GetInfoResponseMessage, NodeError> {
        match self
            .call(Req::GetInfoRequest(GetInfoRequestMessage {}))
            .await?
        {
            Resp::GetInfoResponse(r) => match r.error {
                Some(e) => Err(NodeError::Rpc(e.message)),
                None => Ok(r),
            },
            _ => Err(NodeError::UnexpectedReply),
        }
    }

    /// Confirmed balance in sompi. Needs karlsend running with `--utxoindex`.
    pub async fn get_balance_by_address(&self, address: &str) -> Result<u64, NodeError> {
        let reply = self
            .call(Req::GetBalanceByAddressRequest(
                GetBalanceByAddressRequestMessage {
                    address: address.to_string(),
                },
            ))
            .await?;
        let Resp::GetBalanceByAddressResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        match r.error {
            Some(e) => Err(NodeError::Rpc(e.message)),
            None => Ok(r.balance),
        }
    }

    pub async fn get_balances_by_addresses(
        &self,
        addresses: &[String],
    ) -> Result<Vec<RpcBalancesByAddressesEntry>, NodeError> {
        let reply = self
            .call(Req::GetBalancesByAddressesRequest(
                GetBalancesByAddressesRequestMessage {
                    addresses: addresses.to_vec(),
                },
            ))
            .await?;
        let Resp::GetBalancesByAddressesResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        match r.error {
            Some(e) => Err(NodeError::Rpc(e.message)),
            None => Ok(r.entries),
        }
    }

    pub async fn get_utxos_by_addresses(
        &self,
        addresses: &[String],
    ) -> Result<Vec<RpcUtxosByAddressesEntry>, NodeError> {
        Self::utxo_entries(self.call(utxo_request(addresses)).await?)
    }

    /// The whole UTXO set of one address, however large. Only for callers that share and
    /// cache the result (`utxo_cache`): a pool address is tens of megabytes per call.
    pub async fn get_utxo_set(
        &self,
        address: &str,
    ) -> Result<Vec<RpcUtxosByAddressesEntry>, NodeError> {
        let client = self
            .client
            .clone()
            .max_decoding_message_size(MAX_UTXO_SET_BYTES);
        let limit = self.timeout.max(UTXO_SET_TIMEOUT);
        let request = utxo_request(&[address.to_string()]);
        Self::utxo_entries(Self::call_on(client, request, limit).await?)
    }

    fn utxo_entries(reply: Resp) -> Result<Vec<RpcUtxosByAddressesEntry>, NodeError> {
        let Resp::GetUtxosByAddressesResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        match r.error {
            Some(e) => Err(NodeError::Rpc(e.message)),
            None => Ok(r.entries),
        }
    }

    /// Opens a long-lived stream subscribed to `BlockAdded` notifications.
    ///
    /// Returns the request sender (keep it alive: dropping it ends the stream) and
    /// the reply stream. The first reply is the subscription acknowledgement, which
    /// is checked here; after that the stream yields `BlockAddedNotification`s.
    pub async fn subscribe_block_added(
        &self,
    ) -> Result<
        (
            mpsc::Sender<KarlsendRequest>,
            tonic::Streaming<proto::KarlsendResponse>,
        ),
        NodeError,
    > {
        let mut client = self.client.clone();
        let (tx, rx) = mpsc::channel(4);
        tx.send(KarlsendRequest {
            id: 1,
            payload: Some(Req::NotifyBlockAddedRequest(
                NotifyBlockAddedRequestMessage {
                    command: RpcNotifyCommand::NotifyStart as i32,
                },
            )),
        })
        .await
        .map_err(|_| NodeError::NoReply)?;
        let mut replies =
            tokio::time::timeout(self.timeout, client.message_stream(ReceiverStream::new(rx)))
                .await
                .map_err(|_| NodeError::Timeout)??
                .into_inner();
        // The node may send a notification before the acknowledgement; both are
        // fine, only an explicit error fails the subscription.
        let first = tokio::time::timeout(self.timeout, replies.message())
            .await
            .map_err(|_| NodeError::Timeout)??
            .ok_or(NodeError::NoReply)?;
        match first.payload {
            Some(Resp::NotifyBlockAddedResponse(r)) => {
                if let Some(e) = r.error {
                    return Err(NodeError::Rpc(e.message));
                }
            }
            Some(Resp::BlockAddedNotification(_)) => {}
            _ => return Err(NodeError::UnexpectedReply),
        }
        Ok((tx, replies))
    }

    /// `Some(true)` for blue, `Some(false)` for red, `None` when the node cannot tell
    /// (for example while the block is not merged yet).
    pub async fn get_current_block_color(&self, hash: &str) -> Result<Option<bool>, NodeError> {
        let reply = self
            .call(Req::GetCurrentBlockColorRequest(
                GetCurrentBlockColorRequestMessage {
                    hash: hash.to_string(),
                },
            ))
            .await?;
        let Resp::GetCurrentBlockColorResponse(r) = reply else {
            return Err(NodeError::UnexpectedReply);
        };
        Ok(r.error.is_none().then_some(r.blue))
    }
}
