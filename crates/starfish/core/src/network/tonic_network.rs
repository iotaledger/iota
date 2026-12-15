// Copyright (c) Mysten Labs, Inc.
// Modifications Copyright (c) 2024 IOTA Stiftung
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeMap,
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    num::{NonZeroU32, NonZeroUsize},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt as _, TryStreamExt as _, future, stream};
use hyper_util::client::legacy::connect::HttpConnector;
use iota_http::{PeerConnectionEvent, ServerHandle};
use iota_network_stack::{
    Multiaddr,
    callback::{CallbackLayer, MakeCallbackHandler, ResponseHandler},
    multiaddr::Protocol,
    request_message_timeout::RequestMessageTimeout,
};
use iota_sdk_types::{Ed25519PublicKey, crypto::PublicKeyExt as _};
use iota_tls::AllowPublicKeys;
use parking_lot::RwLock;
use starfish_config::{
    AuthorityIndex, COMMITS_PER_FETCH_CEILING, HEADERS_PER_FETCH_CEILING, MAX_COMMITTEE_SIZE,
    NetworkKeyPair, NetworkPublicKey, TRANSACTIONS_PER_FETCH_CEILING,
};
use tokio::sync::Mutex;
use tokio_stream::iter;
use tonic::{Request, Response, Streaming, codec::CompressionEncoding};
use tower_http::trace::{DefaultMakeSpan, DefaultOnFailure, TraceLayer};
use tracing::{debug, error, info, trace, warn};

use super::{
    BlockBundleStream, ChunkStream, FetchedCommitsAndTransactions, NetworkClient, NetworkService,
    SerializedBlockBundle,
    admission::{AdmissionGuard, AdmissionLayer},
    bounded_codec::{
        EntryLimit, NO_ENTRY_LIMIT, TOO_MANY_ENTRIES_IN_REQUEST, TOO_MANY_ENTRIES_IN_RESPONSE,
    },
    metrics_layer::{MetricsCallbackMaker, MetricsResponseCallback},
    tonic_gen::{
        consensus_service_client::ConsensusServiceClient,
        consensus_service_server::ConsensusService,
    },
};
use crate::{
    CommitIndex, Round,
    block_header::{BlockRef, max_signed_block_header_bytes},
    block_verifier::{MAX_BCS_LENGTH_PREFIX_BYTES, serialized_transactions_size_limit},
    commit::{CommitRange, max_commit_bytes},
    commit_syncer::{
        CommitSyncType, MAX_COMMIT_VOTE_HEADERS_PER_AUTHORITY,
        fast::FETCH_HEADERS_TIMEOUT as FAST_SYNC_HEADER_FETCH_TIMEOUT, max_fetch_attempt_timeout,
    },
    context::Context,
    error::{ConsensusError, ConsensusResult},
    header_synchronizer::FETCH_FROM_PEERS_TIMEOUT as HEADER_SYNC_FETCH_TIMEOUT,
    misbehavior_store::MisbehaviorStore,
    network::{
        tonic_gen::consensus_service_server::ConsensusServiceServer,
        tonic_tls::certificate_server_name,
    },
    transaction_ref::{SERIALIZED_TRANSACTION_REF_BYTES, TransactionRef},
    transactions_synchronizer::FETCH_REQUEST_TIMEOUT as TRANSACTION_SYNC_FETCH_TIMEOUT,
};

// Maximum bytes size in a single fetch_blocks()response.
// TODO: put max RPC response size in protocol config.
pub(crate) const MAX_FETCH_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

// Upper bound on the bytes a fetch response may occupy once collected,
// terminating the stream once exceeded. Each bound mirrors the matching
// server-side per-fetch cap, so an honest peer's response always fits while a
// flooding peer is cut off. Sizing tracks the cap, not the requested count.

/// Bytes a buffer of `count` entries of at most `entry_bytes` each occupies:
/// the payload plus the `Bytes` descriptor every entry carries.
fn buffer_bytes(count: usize, entry_bytes: usize) -> usize {
    count.saturating_mul(entry_bytes.saturating_add(size_of::<Bytes>()))
}

/// Upper bound on the headers a fetch response may carry; a response with
/// more is the peer's fault. Commit sync and live header sync: the requested
/// count, since the server returns only the requested headers. Periodic
/// header sync: the ceiling every configuration respects, since the peer fills
/// gaps up to its own cap.
fn max_fetched_headers(requested_headers: usize, requested_only: bool) -> usize {
    if requested_only {
        requested_headers
    } else {
        HEADERS_PER_FETCH_CEILING
    }
}

/// Header-fetch budget: the upper bound on headers a response may carry,
/// each at the maximum serialized header size for this committee.
fn max_fetch_block_headers_response_bytes(
    context: &Context,
    requested_headers: usize,
    requested_only: bool,
) -> usize {
    buffer_bytes(
        max_fetched_headers(requested_headers, requested_only),
        max_signed_block_header_bytes(context.committee.size()),
    )
}

/// Upper bound on one fetched transaction entry: a `SerializedTransactionsV2`
/// carrying the maximum serialized per-block transaction payload, framed with
/// its `TransactionRef` and length prefix.
pub(crate) fn max_serialized_transactions_entry_bytes(context: &Context) -> usize {
    serialized_transactions_size_limit(context)
        .saturating_add(SERIALIZED_TRANSACTION_REF_BYTES)
        .saturating_add(MAX_BCS_LENGTH_PREFIX_BYTES)
}

/// Transaction-fetch budget: one maximum-size entry per requested reference,
/// since the server serves at most one entry per reference it was asked for.
fn max_fetch_transactions_response_bytes(
    context: &Context,
    requested_transactions: usize,
) -> usize {
    buffer_bytes(
        requested_transactions,
        max_serialized_transactions_entry_bytes(context),
    )
}

// Implements Tonic RPC client for Consensus.
pub(crate) struct TonicClient {
    context: Arc<Context>,
    network_keypair: NetworkKeyPair,
    channel_pool: Arc<ChannelPool>,
}

impl TonicClient {
    pub(crate) fn new(context: Arc<Context>, network_keypair: NetworkKeyPair) -> Self {
        Self {
            context: context.clone(),
            network_keypair,
            channel_pool: Arc::new(ChannelPool::new(context)),
        }
    }

    async fn get_client(
        &self,
        peer: AuthorityIndex,
        timeout: Duration,
    ) -> ConsensusResult<ConsensusServiceClient<Channel>> {
        let channel = self
            .channel_pool
            .get_channel(self.network_keypair.clone(), peer, timeout)
            .await?;
        Ok(self.service_client(channel))
    }

    fn service_client(&self, channel: Channel) -> ConsensusServiceClient<Channel> {
        let config = &self.context.parameters.tonic;
        ConsensusServiceClient::new(channel)
            .max_encoding_message_size(config.request_message_size_limit())
            .max_decoding_message_size(config.message_size_limit)
            .send_compressed(CompressionEncoding::Zstd)
            .accept_compressed(CompressionEncoding::Zstd)
    }
}

// TODO: make sure callsites do not send request to own index, and return error
// otherwise.
#[async_trait]
impl NetworkClient for TonicClient {
    async fn subscribe_block_bundles(
        &self,
        peer: AuthorityIndex,
        last_received: Round,
        timeout: Duration,
    ) -> ConsensusResult<BlockBundleStream> {
        // The subscriber has no other peer to turn to, so it keeps retrying the
        // connection and picks up a peer within a second of it coming up.
        let channel = self
            .channel_pool
            .get_channel_with_retries(self.network_keypair.clone(), peer, timeout)
            .await?;
        let mut client = self.service_client(channel);
        let request = Request::new(stream::once(async move {
            SubscribeBlockBundlesRequest {
                last_received_round: last_received,
            }
        }));
        let response = client.subscribe_block_bundles(request).await.map_err(|e| {
            ConsensusError::NetworkRequest(format!("subscribe_block_bundles failed: {e:?}"))
        })?;
        let stream = response
            .into_inner()
            .take_while(|b| futures::future::ready(b.is_ok()))
            .filter_map(move |b| async move {
                match b {
                    Ok(response) => Some(SerializedBlockBundle {
                        serialized_block_bundle: response.serialized_block_bundle,
                    }),
                    Err(e) => {
                        debug!("Network error received from {}: {e:?}", peer);
                        None
                    }
                }
            });
        let rate_limited_stream =
            tokio_stream::StreamExt::throttle(stream, self.context.parameters.min_block_delay / 2)
                .boxed();
        Ok(rate_limited_stream)
    }

    // Returns a vector of serialized block headers
    async fn fetch_block_headers(
        &self,
        peer: AuthorityIndex,
        block_refs: Vec<BlockRef>,
        highest_accepted_rounds: Vec<Round>,
        timeout: Duration,
    ) -> ConsensusResult<Vec<Bytes>> {
        let mut client = self.get_client(peer, timeout).await?;
        let requested_headers = block_refs.len();
        let requested_only = highest_accepted_rounds.is_empty();
        let mut request = Request::new(FetchBlockHeadersRequest {
            block_refs: block_refs
                .iter()
                .filter_map(|r| match bcs::to_bytes(r) {
                    Ok(serialized) => Some(serialized),
                    Err(e) => {
                        debug!("Failed to serialize block ref {:?}: {e:?}", r);
                        None
                    }
                })
                .collect(),
            highest_accepted_rounds,
        });
        request.set_timeout(timeout);
        let stream = client
            .fetch_block_headers(request)
            .await
            .map_err(|e| {
                if e.code() == tonic::Code::DeadlineExceeded {
                    ConsensusError::NetworkRequestTimeout(format!("fetch_blocks failed: {e:?}"))
                } else {
                    ConsensusError::NetworkRequest(format!("fetch_blocks failed: {e:?}"))
                }
            })?
            .into_inner();

        collect_block_headers(
            &self.context,
            peer,
            stream,
            requested_headers,
            requested_only,
        )
        .await
    }

    async fn fetch_commits(
        &self,
        peer: AuthorityIndex,
        commit_range: CommitRange,
        timeout: Duration,
    ) -> ConsensusResult<(Vec<Bytes>, Vec<Bytes>)> {
        let mut client = self.get_client(peer, timeout).await?;
        let mut request = Request::new(FetchCommitsRequest {
            start: commit_range.start(),
            end: commit_range.end(),
        });
        request.set_timeout(timeout);
        let response = client.fetch_commits(request).await.map_err(|e| {
            if e.message() == TOO_MANY_ENTRIES_IN_RESPONSE {
                ConsensusError::TooManyCommitSyncEntries {
                    peer,
                    limit: FetchCommitsResponse::MAX_ENTRIES,
                }
            } else {
                ConsensusError::NetworkRequest(format!("fetch_commits failed: {e:?}"))
            }
        })?;
        let response = response.into_inner();
        Ok((response.commits, response.certifier_block_headers))
    }

    async fn fetch_latest_block_headers(
        &self,
        peer: AuthorityIndex,
        authorities: Vec<AuthorityIndex>,
        timeout: Duration,
    ) -> ConsensusResult<Vec<Bytes>> {
        let mut client = self.get_client(peer, timeout).await?;
        let mut request = Request::new(FetchLatestBlockHeadersRequest {
            authorities: authorities
                .iter()
                .map(|authority| authority.value() as u32)
                .collect(),
        });
        request.set_timeout(timeout);
        let mut stream = client
            .fetch_latest_block_headers(request)
            .await
            .map_err(|e| {
                if e.code() == tonic::Code::DeadlineExceeded {
                    ConsensusError::NetworkRequestTimeout(format!(
                        "fetch_latest_block_headers failed: {e:?}"
                    ))
                } else {
                    ConsensusError::NetworkRequest(format!(
                        "fetch_latest_block_headers failed: {e:?}"
                    ))
                }
            })?
            .into_inner();
        let mut headers = vec![];
        let mut total_fetched_bytes = 0;
        let max_headers = authorities.len();
        let max_allowed_bytes = max_headers
            .saturating_mul(max_signed_block_header_bytes(self.context.committee.size()));
        loop {
            match stream.message().await {
                Ok(Some(response)) => {
                    let vec_serialized_block_headers = response.vec_serialized_block_header;
                    let received_headers = headers
                        .len()
                        .saturating_add(vec_serialized_block_headers.len());
                    if received_headers > max_headers {
                        return Err(ConsensusError::TooManyFetchedHeadersReturned {
                            peer,
                            requested: max_headers,
                            received: received_headers,
                        });
                    }
                    for b in &vec_serialized_block_headers {
                        total_fetched_bytes += b.len();
                    }
                    headers.extend(vec_serialized_block_headers);
                    if total_fetched_bytes > max_allowed_bytes {
                        info!(
                            "fetch_latest_block_headers() fetched bytes exceeded limit: {} > {}, terminating stream.",
                            total_fetched_bytes, max_allowed_bytes,
                        );
                        break;
                    }
                }
                Ok(None) => {
                    break;
                }
                Err(e) => {
                    // The decoder refuses a message at the first header past its
                    // ceiling, so the message carried at least one more.
                    if e.message() == TOO_MANY_ENTRIES_IN_RESPONSE {
                        return Err(ConsensusError::TooManyFetchedHeadersReturned {
                            peer,
                            requested: max_headers,
                            received: headers
                                .len()
                                .saturating_add(FetchLatestBlockHeadersResponse::MAX_ENTRIES + 1),
                        });
                    }
                    if headers.is_empty() {
                        if e.code() == tonic::Code::DeadlineExceeded {
                            return Err(ConsensusError::NetworkRequestTimeout(format!(
                                "fetch_blocks failed mid-stream: {e:?}"
                            )));
                        }
                        return Err(ConsensusError::NetworkRequest(format!(
                            "fetch_blocks failed mid-stream: {e:?}"
                        )));
                    } else {
                        warn!("fetch_latest_blocks failed mid-stream: {e:?}");
                        break;
                    }
                }
            }
        }
        Ok(headers)
    }

    async fn fetch_transactions(
        &self,
        peer: AuthorityIndex,
        transactions_refs: Vec<TransactionRef>,
        timeout: Duration,
    ) -> ConsensusResult<Vec<Bytes>> {
        let mut client = self.get_client(peer, timeout).await?;
        let transaction_refs: Vec<Vec<u8>> = transactions_refs
            .iter()
            .filter_map(|tx_ref| match bcs::to_bytes(tx_ref) {
                Ok(serialized) => Some(serialized),
                Err(e) => {
                    debug!("Failed to serialize TransactionRef {:?}: {e:?}", tx_ref);
                    None
                }
            })
            .collect();
        let requested_transactions = transaction_refs.len();
        let mut request = Request::new(FetchTransactionsRequest { transaction_refs });

        request.set_timeout(timeout);
        let stream = client
            .fetch_transactions(request)
            .await
            .map_err(|e| {
                if e.code() == tonic::Code::DeadlineExceeded {
                    ConsensusError::NetworkRequestTimeout(format!(
                        "fetch_transactions failed: {e:?}"
                    ))
                } else {
                    ConsensusError::NetworkRequest(format!("fetch_transactions failed: {e:?}"))
                }
            })?
            .into_inner();

        collect_transactions(&self.context, peer, stream, requested_transactions).await
    }

    async fn fetch_commits_and_transactions(
        &self,
        peer: AuthorityIndex,
        commit_range: CommitRange,
        timeout: Duration,
    ) -> ConsensusResult<FetchedCommitsAndTransactions> {
        let mut client = self.get_client(peer, timeout).await?;
        let mut request = Request::new(FetchCommitsAndTransactionsRequest {
            start: commit_range.start(),
            end: commit_range.end(),
        });
        request.set_timeout(timeout);
        let stream = client
            .fetch_commits_and_transactions(request)
            .await
            .map_err(|e| {
                if e.code() == tonic::Code::DeadlineExceeded {
                    ConsensusError::NetworkRequestTimeout(format!(
                        "fetch_commits_and_transactions failed: {e:?}"
                    ))
                } else {
                    ConsensusError::NetworkRequest(format!(
                        "fetch_commits_and_transactions failed: {e:?}"
                    ))
                }
            })?
            .into_inner();

        collect_commits_and_transactions(&self.context, peer, &commit_range, stream).await
    }
}

/// Reads the commits and certifier headers of a
/// `fetch_commits_and_transactions` response stream, which come before its
/// transactions, and returns the rest of the stream as transaction chunks. If
/// the stream is cut by an error after the transactions started, the
/// transaction chunks end with that error; an earlier cut fails the fetch.
async fn collect_commits_and_transactions<S>(
    context: &Context,
    peer: AuthorityIndex,
    commit_range: &CommitRange,
    mut stream: S,
) -> ConsensusResult<FetchedCommitsAndTransactions>
where
    S: Stream<Item = Result<FetchCommitsAndTransactionsResponse, tonic::Status>>
        + Send
        + Unpin
        + 'static,
{
    // Bound the response per element and per category while streaming, since
    // `verify_commits` only runs on the fully-received buffers and so cannot
    // protect them from a malicious server. Commits and certifier headers
    // carry the same count caps `verify_commits` applies (twice the requested
    // range and two headers per authority).
    // Commits are bounded by their total bytes, `max_commit_bytes` for every
    // commit the count cap admits, since `max_commit_bytes` holds for a single
    // commit only when no validator is Byzantine.
    // Transactions carry no configured count cap on the fast path, since the
    // server returns every transaction the committed range references. The
    // commits already received bound them instead: a commit holds at most one
    // `TransactionRef` per 37 bytes it occupies, and the server serves one
    // entry per reference. Their bytes are bounded by the caller, which reads
    // the chunks one at a time and stops at its byte budget.
    let committee_size = context.committee.size();
    let gc_depth = context.protocol_config.gc_depth() as usize;
    let max_commits = CommitSyncType::Fast.max_commits_per_response(commit_range);
    let max_certifier_headers =
        committee_size.saturating_mul(MAX_COMMIT_VOTE_HEADERS_PER_AUTHORITY);
    let max_commits_bytes = max_commits.saturating_mul(max_commit_bytes(committee_size, gc_depth));
    let max_header_size = max_signed_block_header_bytes(committee_size);
    let max_transaction_size = max_serialized_transactions_entry_bytes(context);

    let mut commits = Vec::new();
    let mut commits_bytes = 0usize;
    let mut certifier_block_headers = Vec::new();
    let mut max_transactions = 0usize;

    let first_transactions = loop {
        match stream.try_next().await {
            Ok(Some(response)) => {
                // Commits (typically in the first chunk): count cap + total size.
                if commits.len() + response.commits.len() > max_commits {
                    return Err(ConsensusError::TooManyCommitsFromPeer {
                        peer,
                        count: (commits.len() + response.commits.len()) as CommitIndex,
                        limit: max_commits as CommitIndex,
                    });
                }
                for c in &response.commits {
                    commits_bytes = commits_bytes.saturating_add(c.len());
                    max_transactions =
                        max_transactions.saturating_add(c.len() / SERIALIZED_TRANSACTION_REF_BYTES);
                }
                if commits_bytes > max_commits_bytes {
                    return Err(ConsensusError::TooManyCommitBytes {
                        peer,
                        size: commits_bytes,
                        limit: max_commits_bytes,
                    });
                }
                commits.extend(response.commits);

                // Certifier headers: count cap + per-element size.
                if certifier_block_headers.len() + response.certifier_block_headers.len()
                    > max_certifier_headers
                {
                    return Err(ConsensusError::TooManyCommitVoteHeaders {
                        peer,
                        count: certifier_block_headers.len()
                            + response.certifier_block_headers.len(),
                        limit: max_certifier_headers,
                    });
                }
                for h in &response.certifier_block_headers {
                    if h.len() > max_header_size {
                        return Err(ConsensusError::SerializedBlockHeaderTooLarge {
                            peer,
                            size: h.len(),
                            limit: max_header_size,
                        });
                    }
                }
                certifier_block_headers.extend(response.certifier_block_headers);

                // The first transactions end the commits and headers.
                if !response.transactions.is_empty() {
                    break response.transactions;
                }
            }
            Ok(None) => {
                return Ok(FetchedCommitsAndTransactions {
                    commits,
                    certifier_block_headers,
                    transactions: stream::empty().boxed(),
                });
            }
            Err(e) => {
                if e.message() == TOO_MANY_ENTRIES_IN_RESPONSE {
                    return Err(ConsensusError::TooManyCommitSyncEntries {
                        peer,
                        limit: FetchCommitsAndTransactionsResponse::MAX_ENTRIES,
                    });
                }
                // A cut here can leave commits without the votes that certify
                // them, and checking those would charge the peer for the cut.
                return Err(mid_stream_error(e));
            }
        }
    };

    let first = FetchCommitsAndTransactionsResponse {
        transactions: first_transactions,
        ..Default::default()
    };
    let transactions = TransactionChunks {
        responses: stream::once(future::ready(Ok(first))).chain(stream),
        peer,
        max_transactions,
        max_transaction_size,
        received_transactions: 0,
    }
    .into_stream();
    Ok(FetchedCommitsAndTransactions {
        commits,
        certifier_block_headers,
        transactions,
    })
}

/// The transaction part of a fast commit-sync response stream, with the limits
/// its entries are held to.
struct TransactionChunks<S> {
    responses: S,
    peer: AuthorityIndex,
    /// One entry per `TransactionRef` the received commits can hold.
    max_transactions: usize,
    max_transaction_size: usize,
    received_transactions: usize,
}

impl<S> TransactionChunks<S>
where
    S: Stream<Item = Result<FetchCommitsAndTransactionsResponse, tonic::Status>>
        + Send
        + Unpin
        + 'static,
{
    /// Yields the entries of each response message, ending after the first
    /// error.
    fn into_stream(self) -> ChunkStream {
        stream::unfold(Some(self), |state| async move {
            let mut chunks = state?;
            let response = chunks.responses.next().await?;
            let chunk = chunks.check(response);
            let next = chunk.is_ok().then_some(chunks);
            Some((chunk, next))
        })
        .boxed()
    }

    fn check(
        &mut self,
        response: Result<FetchCommitsAndTransactionsResponse, tonic::Status>,
    ) -> ConsensusResult<Vec<Bytes>> {
        let response = response.map_err(|e| {
            if e.message() == TOO_MANY_ENTRIES_IN_RESPONSE {
                return ConsensusError::TooManyCommitSyncEntries {
                    peer: self.peer,
                    limit: FetchCommitsAndTransactionsResponse::MAX_ENTRIES,
                };
            }
            let error = mid_stream_error(e);
            warn!(
                "fetch_commits_and_transactions from {} failed mid-stream: {error}",
                self.peer
            );
            error
        })?;
        if !response.commits.is_empty() || !response.certifier_block_headers.is_empty() {
            return Err(ConsensusError::CommitDataAfterTransactions { peer: self.peer });
        }
        self.received_transactions = self
            .received_transactions
            .saturating_add(response.transactions.len());
        if self.received_transactions > self.max_transactions {
            return Err(ConsensusError::TooManyFetchedTransactionsReturned(
                self.peer,
            ));
        }
        for t in &response.transactions {
            if t.len() > self.max_transaction_size {
                return Err(ConsensusError::SerializedTransactionsTooLarge {
                    size: t.len(),
                    limit: self.max_transaction_size,
                });
            }
        }
        Ok(response.transactions)
    }
}

/// Maps an error that cut a `fetch_commits_and_transactions` response stream.
fn mid_stream_error(e: tonic::Status) -> ConsensusError {
    if e.code() == tonic::Code::DeadlineExceeded {
        ConsensusError::NetworkRequestTimeout(format!(
            "fetch_commits_and_transactions failed mid-stream: {e:?}"
        ))
    } else {
        ConsensusError::NetworkRequest(format!(
            "fetch_commits_and_transactions failed mid-stream: {e:?}"
        ))
    }
}

/// Collects the chunks of a `fetch_block_headers` response stream into the
/// header buffer. A stream cut by an error after headers arrived yields the
/// delivered chunks.
///
/// Commit sync and live header sync reject more headers than they requested,
/// since the server returns only what was requested. Periodic header sync
/// accepts the peer's gap-fill up to the ceiling every configuration respects,
/// and stops reading once our own cap is held; the caller trims to it.
async fn collect_block_headers<S>(
    context: &Context,
    peer: AuthorityIndex,
    mut stream: S,
    requested_headers: usize,
    requested_only: bool,
) -> ConsensusResult<Vec<Bytes>>
where
    S: Stream<Item = Result<FetchBlockHeadersResponse, tonic::Status>> + Unpin,
{
    let max_headers = max_fetched_headers(requested_headers, requested_only);
    let max_allowed_bytes =
        max_fetch_block_headers_response_bytes(context, requested_headers, requested_only);
    let mut vec_serialized_block_header = vec![];
    let mut total_fetched_bytes = 0;
    loop {
        match stream.try_next().await {
            Ok(Some(response)) => {
                let headers = response.vec_serialized_block_header;
                let received = vec_serialized_block_header
                    .len()
                    .saturating_add(headers.len());
                if received > max_headers {
                    return Err(ConsensusError::TooManyFetchedHeadersReturned {
                        peer,
                        requested: max_headers,
                        received,
                    });
                }
                for b in &headers {
                    // An empty entry still costs its `Bytes` descriptor.
                    total_fetched_bytes += b.len() + size_of::<Bytes>();
                }
                if total_fetched_bytes > max_allowed_bytes {
                    info!(
                        "fetch_block_headers() fetched bytes exceeded limit: {} > {}, terminating stream.",
                        total_fetched_bytes, max_allowed_bytes,
                    );
                    break;
                }
                vec_serialized_block_header.extend(headers);
                if !requested_only
                    && vec_serialized_block_header.len()
                        >= context.parameters.max_headers_per_header_sync_fetch
                {
                    break;
                }
            }
            Ok(None) => {
                break;
            }
            Err(e) => {
                // The decoder refuses a message at the first header past its
                // ceiling, so the message carried at least one more.
                if e.message() == TOO_MANY_ENTRIES_IN_RESPONSE {
                    return Err(ConsensusError::TooManyFetchedHeadersReturned {
                        peer,
                        requested: max_headers,
                        received: vec_serialized_block_header
                            .len()
                            .saturating_add(FetchBlockHeadersResponse::MAX_ENTRIES + 1),
                    });
                }
                if vec_serialized_block_header.is_empty() {
                    if e.code() == tonic::Code::DeadlineExceeded {
                        return Err(ConsensusError::NetworkRequestTimeout(format!(
                            "fetch_block_headers failed mid-stream: {e:?}"
                        )));
                    }
                    return Err(ConsensusError::NetworkRequest(format!(
                        "fetch_block_headers failed mid-stream: {e:?}"
                    )));
                } else {
                    warn!("fetch_block_headers failed mid-stream: {e:?}");
                    break;
                }
            }
        }
    }
    Ok(vec_serialized_block_header)
}

/// Collects the chunks of a `fetch_transactions` response stream into the
/// transaction buffer. A stream cut by an error after entries arrived yields
/// the delivered chunks.
///
/// The entry count is bounded to the request, since the server serves one
/// entry per reference it was asked for.
async fn collect_transactions<S>(
    context: &Context,
    peer: AuthorityIndex,
    mut stream: S,
    requested_transactions: usize,
) -> ConsensusResult<Vec<Bytes>>
where
    S: Stream<Item = Result<FetchTransactionsResponse, tonic::Status>> + Unpin,
{
    let max_entry_bytes = max_serialized_transactions_entry_bytes(context);
    let max_allowed_bytes = max_fetch_transactions_response_bytes(context, requested_transactions);
    let mut total_fetched_bytes = 0;
    let mut vec_serialized_transactions = vec![];
    loop {
        match stream.try_next().await {
            Ok(Some(response)) => {
                let transactions = response.vec_serialized_transactions;
                if vec_serialized_transactions
                    .len()
                    .saturating_add(transactions.len())
                    > requested_transactions
                {
                    return Err(ConsensusError::TooManyFetchedTransactionsReturned(peer));
                }
                for b in &transactions {
                    if b.len() > max_entry_bytes {
                        return Err(ConsensusError::SerializedTransactionsTooLarge {
                            size: b.len(),
                            limit: max_entry_bytes,
                        });
                    }
                    // An empty entry still costs its `Bytes` descriptor.
                    total_fetched_bytes += b.len() + size_of::<Bytes>();
                }
                if total_fetched_bytes > max_allowed_bytes {
                    info!(
                        "fetch_transactions() fetched bytes exceeded limit: {} > {}, terminating stream.",
                        total_fetched_bytes, max_allowed_bytes,
                    );
                    break;
                }
                vec_serialized_transactions.extend(transactions);
            }
            Ok(None) => {
                break;
            }
            Err(e) => {
                if e.message() == TOO_MANY_ENTRIES_IN_RESPONSE {
                    return Err(ConsensusError::TooManyFetchedTransactionsReturned(peer));
                }
                if vec_serialized_transactions.is_empty() {
                    if e.code() == tonic::Code::DeadlineExceeded {
                        return Err(ConsensusError::NetworkRequestTimeout(format!(
                            "fetch_transactions failed mid-stream: {e:?}"
                        )));
                    }
                    return Err(ConsensusError::NetworkRequest(format!(
                        "fetch_transactions failed mid-stream: {e:?}"
                    )));
                } else {
                    warn!("fetch_transactions failed mid-stream: {e:?}");
                    break;
                }
            }
        }
    }
    Ok(vec_serialized_transactions)
}

// Tonic channel wrapped with layers.
type Channel = iota_network_stack::callback::Callback<
    tower_http::trace::Trace<
        tonic_rustls::Channel,
        tower_http::classify::SharedClassifier<tower_http::classify::GrpcErrorsAsFailures>,
    >,
    MetricsCallbackMaker,
>;

/// Manages a pool of connections to peers to avoid constantly reconnecting,
/// which can be expensive.
struct ChannelPool {
    context: Arc<Context>,
    // Size is limited by known authorities in the committee.
    channels: RwLock<BTreeMap<AuthorityIndex, Channel>>,
    /// Held while connecting to the peer at that index, so callers that miss
    /// the pool at the same time share one connection instead of each
    /// opening their own.
    connecting: Vec<Mutex<()>>,
}

impl ChannelPool {
    fn new(context: Arc<Context>) -> Self {
        let connecting = (0..context.committee.size())
            .map(|_| Mutex::new(()))
            .collect();
        Self {
            context,
            channels: RwLock::new(BTreeMap::new()),
            connecting,
        }
    }

    /// Returns the pooled channel to `peer`, connecting to it first if there is
    /// none. Fails as soon as one connection attempt fails.
    async fn get_channel(
        &self,
        network_keypair: NetworkKeyPair,
        peer: AuthorityIndex,
        timeout: Duration,
    ) -> ConsensusResult<Channel> {
        let deadline = tokio::time::Instant::now() + timeout;
        self.connect_once(network_keypair, peer, timeout, deadline)
            .await
    }

    /// Returns the pooled channel to `peer`, retrying a failed connection
    /// attempt every second until `timeout` elapses.
    async fn get_channel_with_retries(
        &self,
        network_keypair: NetworkKeyPair,
        peer: AuthorityIndex,
        timeout: Duration,
    ) -> ConsensusResult<Channel> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let error = match self
                .connect_once(network_keypair.clone(), peer, timeout, deadline)
                .await
            {
                Ok(channel) => return Ok(channel),
                Err(e) => e,
            };
            self.context
                .metrics
                .node_metrics
                .subscriber_connect_failures
                .with_label_values(&[self.context.authority_hostname(peer)])
                .inc();
            let retry_at = tokio::time::Instant::now() + Duration::from_secs(1);
            if retry_at >= deadline {
                return Err(error);
            }
            tokio::time::sleep_until(retry_at).await;
        }
    }

    /// Returns the pooled channel to `peer`, or makes one attempt to connect to
    /// it by `deadline`. The new channel reconnects later within
    /// `connect_timeout`.
    async fn connect_once(
        &self,
        network_keypair: NetworkKeyPair,
        peer: AuthorityIndex,
        connect_timeout: Duration,
        deadline: tokio::time::Instant,
    ) -> ConsensusResult<Channel> {
        {
            let channels = self.channels.read();
            if let Some(channel) = channels.get(&peer) {
                return Ok(channel.clone());
            }
        }

        let Ok(_connecting) =
            tokio::time::timeout_at(deadline, self.connecting[peer.value()].lock()).await
        else {
            return Err(ConsensusError::NetworkClientConnection(format!(
                "Timed out waiting for another connection attempt to {peer}"
            )));
        };
        // Another caller may have connected while this one waited for the lock.
        {
            let channels = self.channels.read();
            if let Some(channel) = channels.get(&peer) {
                return Ok(channel.clone());
            }
        }

        let authority = self.context.committee.authority(peer);
        let address = to_host_port_str(&authority.address).map_err(|e| {
            ConsensusError::NetworkConfig(format!("Cannot convert address to host:port: {e:?}"))
        })?;
        let address = format!("https://{address}");
        let config = &self.context.parameters.tonic;
        let buffer_size = config.connection_buffer_size;
        let client_tls_config = iota_tls::create_rustls_client_config(
            self.context
                .committee
                .authority(peer)
                .network_key
                .clone()
                .into_inner(),
            certificate_server_name(&self.context),
            Some(network_keypair.private_key()),
        );
        let endpoint = tonic_rustls::Channel::from_shared(address.clone())
            .map_err(|e| ConsensusError::NetworkConfig(format!("invalid URI '{address}': {e}")))?
            .connect_timeout(connect_timeout)
            .initial_connection_window_size(Some(buffer_size as u32))
            .initial_stream_window_size(Some(buffer_size as u32 / 2))
            .keep_alive_while_idle(true)
            .keep_alive_timeout(config.keepalive_interval)
            .http2_keep_alive_interval(config.keepalive_interval)
            // tcp keepalive is probably unnecessary and is unsupported by msim.
            .user_agent("starfish")
            .unwrap()
            .tls_config(client_tls_config)
            .map_err(|e| {
                ConsensusError::NetworkConfig(format!(
                    "cannot derive TLS server name from '{address}': {e:?}"
                ))
            })?;

        // `Endpoint::connect` bounds only the TCP connect by `connect_timeout`.
        // Passing the connector in bounds every connection attempt of the
        // channel, TLS handshake included, so a reconnect to a peer that
        // stalls the handshake gives up too.
        let mut http = HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(true);
        http.set_connect_timeout(Some(connect_timeout));

        trace!("Connecting to endpoint at {address}");
        let channel =
            match tokio::time::timeout_at(deadline, endpoint.connect_with_connector(http)).await {
                Ok(Ok(channel)) => channel,
                Ok(Err(e)) => {
                    debug!("Failed to connect to endpoint at {address}: {e:?}");
                    return Err(ConsensusError::NetworkClientConnection(format!(
                        "Failed to connect to endpoint at {address}: {e:?}"
                    )));
                }
                Err(_) => {
                    return Err(ConsensusError::NetworkClientConnection(format!(
                        "Timed out connecting to endpoint at {address}"
                    )));
                }
            };
        trace!("Connected to {address}");

        let channel = tower::ServiceBuilder::new()
            .layer(CallbackLayer::new(MetricsCallbackMaker::new(
                self.context.metrics.network_metrics.outbound.clone(),
                self.context.parameters.tonic.excessive_message_size,
            )))
            .layer(
                TraceLayer::new_for_grpc()
                    .make_span_with(DefaultMakeSpan::new().level(tracing::Level::TRACE))
                    .on_failure(DefaultOnFailure::new().level(tracing::Level::DEBUG)),
            )
            .service(channel);

        self.channels.write().insert(peer, channel.clone());
        Ok(channel)
    }
}

/// Proxies Tonic requests to NetworkService with actual handler implementation.
struct TonicServiceProxy<S: NetworkService> {
    context: Arc<Context>,
    service: Arc<S>,
}

impl<S: NetworkService> TonicServiceProxy<S> {
    fn new(context: Arc<Context>, service: Arc<S>) -> Self {
        Self { context, service }
    }
}

#[async_trait]
impl<S: NetworkService> ConsensusService for TonicServiceProxy<S> {
    type SubscribeBlockBundlesStream =
        Pin<Box<dyn Stream<Item = Result<SubscribeBlockBundlesResponse, tonic::Status>> + Send>>;

    async fn subscribe_block_bundles(
        &self,
        request: Request<Streaming<SubscribeBlockBundlesRequest>>,
    ) -> Result<Response<Self::SubscribeBlockBundlesStream>, tonic::Status> {
        let Some(peer_index) = request
            .extensions()
            .get::<PeerInfo>()
            .map(|p| p.authority_index)
        else {
            return Err(tonic::Status::internal("PeerInfo not found"));
        };
        let mut request_stream = request.into_inner();
        let subscribe_request_timeout = self.context.parameters.tonic.subscribe_request_timeout;
        let first_message = if subscribe_request_timeout.is_zero() {
            request_stream.next().await
        } else {
            match tokio::time::timeout(subscribe_request_timeout, request_stream.next()).await {
                Ok(message) => message,
                Err(_) => {
                    debug!(
                        "subscribe_block_bundles() request from {} not received within {:?}",
                        peer_index, subscribe_request_timeout
                    );
                    return Err(tonic::Status::deadline_exceeded(
                        "Subscription request not received in time",
                    ));
                }
            }
        };
        let first_request = match first_message {
            Some(Ok(r)) => r,
            Some(Err(e)) => {
                debug!(
                    "subscribe_block_bundles() request from {} failed: {e:?}",
                    peer_index
                );
                return Err(tonic::Status::invalid_argument("Request error"));
            }
            None => {
                return Err(tonic::Status::invalid_argument("Missing request"));
            }
        };
        let stream = self
            .service
            .handle_subscribe_block_bundles_request(peer_index, first_request.last_received_round)
            .await
            .map_err(|e| tonic::Status::internal(format!("{e:?}")))?
            .map(|serialized_block_bundle| {
                Ok(SubscribeBlockBundlesResponse {
                    serialized_block_bundle: serialized_block_bundle.serialized_block_bundle,
                })
            });
        let rate_limited_stream =
            tokio_stream::StreamExt::throttle(stream, self.context.parameters.min_block_delay / 2)
                .boxed();
        Ok(Response::new(rate_limited_stream))
    }

    type FetchBlockHeadersStream =
        Pin<Box<dyn Stream<Item = Result<FetchBlockHeadersResponse, tonic::Status>> + Send>>;

    async fn fetch_block_headers(
        &self,
        request: Request<FetchBlockHeadersRequest>,
    ) -> Result<Response<Self::FetchBlockHeadersStream>, tonic::Status> {
        let Some(peer_index) = request
            .extensions()
            .get::<PeerInfo>()
            .map(|p| p.authority_index)
        else {
            return Err(tonic::Status::internal("PeerInfo not found"));
        };
        let admission_guard = request.extensions().get::<Arc<AdmissionGuard>>().cloned();
        let inner = request.into_inner();
        let highest_accepted_rounds = inner.highest_accepted_rounds;
        let max_fetch_size = self
            .context
            .parameters
            .max_headers_per_fetch(highest_accepted_rounds.is_empty());
        if inner.block_refs.len() > max_fetch_size {
            warn!(
                "Truncated fetch headers request from {} to {} blocks for peer {}",
                inner.block_refs.len(),
                max_fetch_size,
                peer_index
            );
        }
        let block_refs = inner
            .block_refs
            .into_iter()
            .take(max_fetch_size)
            .filter_map(|serialized| match bcs::from_bytes(&serialized) {
                Ok(r) => Some(r),
                Err(e) => {
                    debug!("Failed to deserialize block ref {:?}: {e:?}", serialized);
                    None
                }
            })
            .collect();
        let stream = self
            .service
            .handle_fetch_headers(
                peer_index,
                block_refs,
                highest_accepted_rounds,
                admission_guard,
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("{e:?}")))?
            .map_ok(|block_headers| FetchBlockHeadersResponse {
                vec_serialized_block_header: block_headers,
            })
            .map_err(|e| tonic::Status::internal(format!("{e:?}")))
            .boxed();
        Ok(Response::new(stream))
    }

    async fn fetch_commits(
        &self,
        request: Request<FetchCommitsRequest>,
    ) -> Result<Response<FetchCommitsResponse>, tonic::Status> {
        let Some(peer_index) = request
            .extensions()
            .get::<PeerInfo>()
            .map(|p| p.authority_index)
        else {
            return Err(tonic::Status::internal("PeerInfo not found"));
        };
        let request = request.into_inner();
        let (commits, certifier_block_headers) = self
            .service
            .handle_fetch_commits(
                peer_index,
                (request.start..=request.end).into(),
                CommitSyncType::Regular,
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("{e:?}")))?;
        let commits = commits
            .into_iter()
            .map(|c| c.serialized().clone())
            .collect();
        let certifier_block_headers = certifier_block_headers
            .into_iter()
            .map(|bh| bh.serialized().clone())
            .collect();
        Ok(Response::new(FetchCommitsResponse {
            commits,
            certifier_block_headers,
        }))
    }

    type FetchCommitsAndTransactionsStream = Pin<
        Box<dyn Stream<Item = Result<FetchCommitsAndTransactionsResponse, tonic::Status>> + Send>,
    >;

    async fn fetch_commits_and_transactions(
        &self,
        request: Request<FetchCommitsAndTransactionsRequest>,
    ) -> Result<Response<Self::FetchCommitsAndTransactionsStream>, tonic::Status> {
        let Some(peer_index) = request
            .extensions()
            .get::<PeerInfo>()
            .map(|p| p.authority_index)
        else {
            return Err(tonic::Status::internal("PeerInfo not found"));
        };
        let admission_guard = request.extensions().get::<Arc<AdmissionGuard>>().cloned();
        let request = request.into_inner();
        let FetchedCommitsAndTransactions {
            commits: serialized_commits,
            certifier_block_headers: serialized_headers,
            transactions,
        } = self
            .service
            .handle_fetch_commits_and_transactions(
                peer_index,
                (request.start..=request.end).into(),
                admission_guard,
            )
            .await
            .map_err(|e| match e {
                ConsensusError::TransactionsNotAvailable { .. } => {
                    tonic::Status::unavailable(e.to_string())
                }
                e => tonic::Status::internal(format!("{e:?}")),
            })?;

        // Build response as a stream of chunks to stay under gRPC message size limit,
        // with the commits and certifier headers ahead of the transaction chunks.
        let responses = commit_and_header_messages(
            serialized_commits,
            serialized_headers,
            MAX_FETCH_RESPONSE_BYTES,
        )
        .into_iter()
        .map(Ok);
        let transactions = transactions.map(|chunk| {
            chunk
                .map(|transactions| FetchCommitsAndTransactionsResponse {
                    transactions,
                    ..Default::default()
                })
                .map_err(|e| tonic::Status::internal(format!("{e:?}")))
        });
        Ok(Response::new(iter(responses).chain(transactions).boxed()))
    }

    type FetchLatestBlockHeadersStream =
        Pin<Box<dyn Stream<Item = Result<FetchLatestBlockHeadersResponse, tonic::Status>> + Send>>;

    async fn fetch_latest_block_headers(
        &self,
        request: Request<FetchLatestBlockHeadersRequest>,
    ) -> Result<Response<Self::FetchLatestBlockHeadersStream>, tonic::Status> {
        let Some(peer_index) = request
            .extensions()
            .get::<PeerInfo>()
            .map(|p| p.authority_index)
        else {
            return Err(tonic::Status::internal("PeerInfo not found"));
        };
        let inner = request.into_inner();

        // Convert the authority indexes and validate them
        let mut authorities = vec![];
        for authority in inner.authorities.into_iter() {
            let Some(authority) = self
                .context
                .committee
                .to_authority_index(authority as usize)
            else {
                return Err(tonic::Status::internal(format!(
                    "Invalid authority index provided {authority}"
                )));
            };
            authorities.push(authority);
        }

        let blocks = self
            .service
            .handle_fetch_latest_block_headers(peer_index, authorities)
            .await
            .map_err(|e| tonic::Status::internal(format!("{e:?}")))?;
        let responses: std::vec::IntoIter<Result<FetchLatestBlockHeadersResponse, tonic::Status>> =
            chunk_data(blocks, MAX_FETCH_RESPONSE_BYTES)
                .into_iter()
                .map(|block_headers| {
                    Ok(FetchLatestBlockHeadersResponse {
                        vec_serialized_block_header: block_headers,
                    })
                })
                .collect::<Vec<_>>()
                .into_iter();
        let stream = iter(responses).boxed();
        Ok(Response::new(stream))
    }

    async fn get_latest_rounds(
        &self,
        _request: Request<GetLatestRoundsRequest>,
    ) -> Result<Response<GetLatestRoundsResponse>, tonic::Status> {
        // This RPC is kept in the service definition for backward compatibility,
        // but is not supported by Starfish.
        error!("get_latest_rounds() is deprecated in starfish and should not be called");
        Err(tonic::Status::unimplemented(DEPRECATED_METHOD_MESSAGE))
    }

    type FetchTransactionsStream =
        Pin<Box<dyn Stream<Item = Result<FetchTransactionsResponse, tonic::Status>> + Send>>;

    async fn fetch_transactions(
        &self,
        request: Request<FetchTransactionsRequest>,
    ) -> Result<Response<Self::FetchTransactionsStream>, tonic::Status> {
        let Some(peer_index) = request
            .extensions()
            .get::<PeerInfo>()
            .map(|p| p.authority_index)
        else {
            return Err(tonic::Status::internal("PeerInfo not found"));
        };
        let admission_guard = request.extensions().get::<Arc<AdmissionGuard>>().cloned();

        let request = request.into_inner();
        let committed_transactions_refs: Vec<TransactionRef> = request
            .transaction_refs
            .iter()
            .filter_map(|r| match bcs::from_bytes::<TransactionRef>(r) {
                Ok(transaction_ref) => Some(transaction_ref),
                Err(e) => {
                    debug!("Failed to deserialize transaction ref: {e:?}");
                    None
                }
            })
            .collect();

        let stream = self
            .service
            .handle_fetch_transactions(peer_index, committed_transactions_refs, admission_guard)
            .await
            .map_err(|e| tonic::Status::internal(format!("fetch_transactions failed: {e:?}")))?
            .map_ok(|transactions| FetchTransactionsResponse {
                vec_serialized_transactions: transactions,
            })
            .map_err(|e| tonic::Status::internal(format!("fetch_transactions failed: {e:?}")))
            .boxed();
        Ok(Response::new(stream))
    }
}

/// Manages the lifecycle of Tonic network client and service. Typical usage
/// during initialization:
/// 1. Create a new `TonicManager`.
/// 2. Take `TonicClient` from `TonicManager::client()`.
/// 3. Create consensus components.
/// 4. Create `TonicService` for consensus service handler.
/// 5. Install `TonicService` to `TonicManager` with `TonicManager::install_service()`.
pub(crate) struct TonicManager<S>
where
    S: NetworkService,
{
    context: Arc<Context>,
    network_keypair: NetworkKeyPair,
    client: Arc<TonicClient>,
    server: Option<ServerHandle>,
    _marker: std::marker::PhantomData<S>,
    /// Time the server gives a response to be fully written.
    send_timeout: Duration,
}

/// Long-lived server-streaming RPCs exempt from the server-side fallback
/// request timeout and from the request-message deadline: they carry no
/// client `grpc-timeout`, and their request is a client stream that stays
/// open with the subscription. Bounded RPCs are not listed.
const TIMEOUT_EXEMPT_PATHS: &[&str] = &["/consensus.ConsensusService/SubscribeBlockBundles"];

/// Connections a single committee peer may hold on the consensus listener at
/// once. One is enough to serve a peer: the channel pool keeps a single
/// connection per authority and multiplexes every RPC over it. The rest is
/// headroom for a reconnect whose predecessor has not been reaped yet.
const MAX_CONNECTIONS_PER_PEER: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// Time a bounded RPC has to deliver its request message after its headers;
/// a request still waiting for it is answered with `DEADLINE_EXCEEDED`, which
/// releases its admission slot. Requests are at most
/// `max_request_message_size`, so any working link delivers them well within
/// this. Paths in `TIMEOUT_EXEMPT_PATHS` carry client streams and are exempt.
#[cfg(not(test))]
const REQUEST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(10);
/// Long enough that `request_timeout` still cuts the tests that rely on it.
#[cfg(test)]
const REQUEST_MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Time a response has to be fully written after its handler returned it. A
/// peer that stops reading leaves the stream parked with the rest of the
/// response, the encoder buffer and the admission slots in it; past this the
/// body gives them up, keeping only the peer's own slot until the stream ends.
/// The block-subscription stream is exempt. It equals the longest any
/// requester waits for one fetch attempt, so a read the peer still waits for
/// is never cut.
fn response_send_timeout() -> Duration {
    max_fetch_attempt_timeout()
        .max(FAST_SYNC_HEADER_FETCH_TIMEOUT)
        .max(HEADER_SYNC_FETCH_TIMEOUT)
        .max(TRANSACTION_SYNC_FETCH_TIMEOUT)
}

impl<S: NetworkService> TonicManager<S> {
    pub(crate) fn new(context: Arc<Context>, network_keypair: NetworkKeyPair) -> Self {
        Self {
            context: context.clone(),
            network_keypair: network_keypair.clone(),
            client: Arc::new(TonicClient::new(context, network_keypair)),
            server: None,
            _marker: std::marker::PhantomData,
            send_timeout: response_send_timeout(),
        }
    }

    pub fn client(&self) -> Arc<TonicClient> {
        self.client.clone()
    }

    /// Starts serving `service`. Misbehaviors found before a request reaches
    /// the service are recorded in `misbehavior_store`.
    pub async fn install_service(
        &mut self,
        service: Arc<S>,
        misbehavior_store: Arc<MisbehaviorStore>,
    ) {
        self.context
            .metrics
            .network_metrics
            .network_type
            .with_label_values(&["tonic"])
            .set(1);

        info!("Starting tonic service");

        let authority = self.context.committee.authority(self.context.own_index);
        // By default, bind to the unspecified address to allow the actual address to be
        // assigned. But bind to localhost if it is requested.
        let own_address = if authority.address.is_localhost_ip() {
            authority.address.clone()
        } else {
            authority.address.with_zero_ip()
        };
        let own_address = to_socket_addr(&own_address).unwrap();
        let service = TonicServiceProxy::new(self.context.clone(), service);
        let config = &self.context.parameters.tonic;

        let connections_info = Arc::new(ConnectionsInfo::new(self.context.clone()));
        let layers = tower::ServiceBuilder::new()
            // Add a layer to extract a peer's PeerInfo from their TLS certs
            .map_request({
                let connections_info = connections_info.clone();
                move |mut request: http::Request<_>| {
                    if let Some(peer_certificates) =
                        request.extensions().get::<iota_http::PeerCertificates>()
                    {
                        if let Some(peer_info) =
                            peer_info_from_certs(&connections_info, peer_certificates)
                        {
                            request.extensions_mut().insert(peer_info);
                        }
                    }
                    request
                }
            })
            .layer(CallbackLayer::new(MetricsCallbackMaker::new(
                self.context.metrics.network_metrics.inbound.clone(),
                self.context.parameters.tonic.excessive_message_size,
            )))
            .layer(
                TraceLayer::new_for_grpc()
                    .make_span_with(DefaultMakeSpan::new().level(tracing::Level::TRACE))
                    .on_failure(DefaultOnFailure::new().level(tracing::Level::DEBUG)),
            )
            .layer_fn({
                // A zero `request_timeout` disables the server-side fallback deadline.
                let server_timeout =
                    (!config.request_timeout.is_zero()).then_some(config.request_timeout);
                move |service| {
                    iota_network_stack::grpc_timeout::GrpcTimeout::new_with_exempt_paths(
                        service,
                        server_timeout,
                        TIMEOUT_EXEMPT_PATHS,
                    )
                }
            })
            // Innermost, so a rejected request is still counted and traced by
            // the layers above, and a request stalled in decode has its slots
            // given back when the timeout above fires.
            .layer(AdmissionLayer::new(
                self.context.clone(),
                self.send_timeout,
                misbehavior_store,
            ));

        let consensus_service_server = ConsensusServiceServer::new(service)
            .max_encoding_message_size(config.message_size_limit)
            .max_decoding_message_size(config.request_message_size_limit())
            .send_compressed(CompressionEncoding::Zstd)
            .accept_compressed(CompressionEncoding::Zstd);
        let consensus_service_server = RequestMessageTimeout::new(
            consensus_service_server,
            REQUEST_MESSAGE_TIMEOUT,
            TIMEOUT_EXEMPT_PATHS,
        );

        let consensus_service = tonic::service::Routes::new(consensus_service_server)
            .into_axum_router()
            .route_layer(layers);

        let tls_server_config = iota_tls::create_rustls_server_config_with_client_verifier(
            self.network_keypair.clone().private_key(),
            certificate_server_name(&self.context),
            AllowPublicKeys::new(
                self.context
                    .committee
                    .authorities()
                    .map(|(_i, a)| a.network_key.clone().into_inner())
                    .collect(),
            ),
        );

        // Calculate some metrics around send/recv buffer sizes for the current
        // machine/OS
        #[cfg(not(msim))]
        {
            let tcp_connection_metrics =
                &self.context.metrics.network_metrics.tcp_connection_metrics;

            // Try creating an ephemeral port to test the highest allowed send and recv
            // buffer sizes. Buffer sizes are not set explicitly on the socket
            // used for real traffic, to allow the OS to set appropriate values.
            {
                let ephemeral_addr = SocketAddr::new(own_address.ip(), 0);
                let ephemeral_socket = create_socket(&ephemeral_addr);
                tcp_connection_metrics
                    .socket_send_buffer_size
                    .set(ephemeral_socket.send_buffer_size().unwrap_or(0) as i64);
                tcp_connection_metrics
                    .socket_recv_buffer_size
                    .set(ephemeral_socket.recv_buffer_size().unwrap_or(0) as i64);

                if let Err(e) = ephemeral_socket.set_send_buffer_size(32 << 20) {
                    info!("Failed to set send buffer size: {e:?}");
                }
                if let Err(e) = ephemeral_socket.set_recv_buffer_size(32 << 20) {
                    info!("Failed to set recv buffer size: {e:?}");
                }
                if ephemeral_socket.bind(ephemeral_addr).is_ok() {
                    tcp_connection_metrics
                        .socket_send_buffer_max_size
                        .set(ephemeral_socket.send_buffer_size().unwrap_or(0) as i64);
                    tcp_connection_metrics
                        .socket_recv_buffer_max_size
                        .set(ephemeral_socket.recv_buffer_size().unwrap_or(0) as i64);
                };
            }
        }

        let http_config = iota_http::Config::default()
            .initial_connection_window_size(NonZeroU32::new(64 << 20))
            .initial_stream_window_size(NonZeroU32::new(32 << 20))
            .max_concurrent_streams(NonZeroU32::new(config.max_concurrent_streams))
            .http2_keepalive_interval(Some(config.keepalive_interval))
            .http2_keepalive_timeout(Some(config.keepalive_interval))
            .accept_http1(false)
            .max_connections_per_peer(Some(MAX_CONNECTIONS_PER_PEER))
            .on_peer_connection_event({
                let context = self.context.clone();
                let connections_info = connections_info.clone();
                move |peer_public_key, event| {
                    let Some(authority_index) =
                        authority_index_from_key(&connections_info, peer_public_key)
                    else {
                        return;
                    };
                    let hostname = &context.committee.authority(authority_index).hostname;
                    let network_metrics = &context.metrics.network_metrics;
                    match event {
                        PeerConnectionEvent::Established { held }
                        | PeerConnectionEvent::Closed { held } => network_metrics
                            .inbound_connections
                            .with_label_values(&[hostname])
                            .set(held as i64),
                        PeerConnectionEvent::RefusedAtLimit { .. } => network_metrics
                            .inbound_connections_refused
                            .with_label_values(&[hostname])
                            .inc(),
                    }
                }
            });

        // Create server
        //
        // During simtest crash/restart tests there may be an older instance of
        // consensus running that is bound to the TCP port of `own_address` that
        // hasn't finished relinquishing control of the port yet. So instead of
        // crashing when the address is inuse, we will retry for a short/
        // reasonable period of time before giving up.
        let deadline = Instant::now() + Duration::from_secs(20);
        let server = loop {
            match iota_http::Builder::new()
                .config(http_config.clone())
                .tls_config(tls_server_config.clone())
                .serve(own_address, consensus_service.clone())
            {
                Ok(server) => break server,
                Err(err) => {
                    warn!("Error starting consensus server: {err:?}");
                    if Instant::now() > deadline {
                        panic!("Failed to start consensus server within required deadline");
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };

        info!("Server started at: {own_address}");
        self.server = Some(server);
    }

    pub async fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }

        self.context
            .metrics
            .network_metrics
            .network_type
            .with_label_values(&["tonic"])
            .set(0);
    }
}

// Ensure that if there is an active network running that it is shutdown when
// the TonicManager is dropped.
impl<S: NetworkService> Drop for TonicManager<S> {
    fn drop(&mut self) {
        if let Some(server) = self.server.as_ref() {
            server.trigger_shutdown();
        }
    }
}

/// Resolves a peer's raw network public key to its index in the committee.
fn authority_index_from_key(
    connections_info: &ConnectionsInfo,
    public_key: &[u8],
) -> Option<AuthorityIndex> {
    let public_key = Ed25519PublicKey::from_bytes(public_key).ok()?;
    connections_info.authority_index(&NetworkPublicKey::new(public_key))
}

// TODO: improve iota-http to allow for providing a MakeService so that this can
// be done once per connection
fn peer_info_from_certs(
    connections_info: &ConnectionsInfo,
    peer_certificates: &iota_http::PeerCertificates,
) -> Option<PeerInfo> {
    let certs = peer_certificates.peer_certs();

    if certs.len() != 1 {
        trace!(
            "Unexpected number of certificates from TLS stream: {}",
            certs.len()
        );
        return None;
    }
    trace!("Received {} certificates", certs.len());
    let public_key = iota_tls::public_key_from_certificate(&certs[0])
        .map_err(|e| {
            trace!("Failed to extract public key from certificate: {e:?}");
            e
        })
        .ok()?;
    let client_public_key = NetworkPublicKey::new(public_key);
    let Some(authority_index) = connections_info.authority_index(&client_public_key) else {
        error!("Failed to find the authority with public key {client_public_key:?}");
        return None;
    };
    Some(PeerInfo { authority_index })
}

/// Attempts to convert a multiaddr of the form `/[ip4,ip6,dns]/{}/udp/{port}`
/// into a host:port string.
fn to_host_port_str(addr: &Multiaddr) -> Result<String, String> {
    let mut iter = addr.iter();

    match (iter.next(), iter.next()) {
        (Some(Protocol::Ip4(ipaddr)), Some(Protocol::Udp(port))) => Ok(format!("{ipaddr}:{port}")),
        (Some(Protocol::Ip6(ipaddr)), Some(Protocol::Udp(port))) => {
            Ok(format!("{}", SocketAddrV6::new(ipaddr, port, 0, 0)))
        }
        (Some(Protocol::Dns(hostname)), Some(Protocol::Udp(port))) => {
            Ok(format!("{hostname}:{port}"))
        }

        _ => Err(format!("unsupported multiaddr: {addr}")),
    }
}

/// Attempts to convert a multiaddr of the form `/[ip4,ip6]/{}/[udp,tcp]/{port}`
/// into a SocketAddr value.
pub fn to_socket_addr(addr: &Multiaddr) -> Result<SocketAddr, String> {
    let mut iter = addr.iter();

    match (iter.next(), iter.next()) {
        (Some(Protocol::Ip4(ipaddr)), Some(Protocol::Udp(port)))
        | (Some(Protocol::Ip4(ipaddr)), Some(Protocol::Tcp(port))) => {
            Ok(SocketAddr::V4(SocketAddrV4::new(ipaddr, port)))
        }

        (Some(Protocol::Ip6(ipaddr)), Some(Protocol::Udp(port)))
        | (Some(Protocol::Ip6(ipaddr)), Some(Protocol::Tcp(port))) => {
            Ok(SocketAddr::V6(SocketAddrV6::new(ipaddr, port, 0, 0)))
        }

        _ => Err(format!("unsupported multiaddr: {addr}")),
    }
}

#[cfg(not(msim))]
fn create_socket(address: &SocketAddr) -> tokio::net::TcpSocket {
    let socket = if address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()
    } else if address.is_ipv6() {
        tokio::net::TcpSocket::new_v6()
    } else {
        panic!("Invalid own address: {address:?}");
    }
    .unwrap_or_else(|e| panic!("Cannot create TCP socket: {e:?}"));
    if let Err(e) = socket.set_nodelay(true) {
        info!("Failed to set TCP_NODELAY: {e:?}");
    }
    if let Err(e) = socket.set_reuseaddr(true) {
        info!("Failed to set SO_REUSEADDR: {e:?}");
    }
    socket
}

/// Looks up authority index by authority public key.
///
/// TODO: Add connection monitoring, and keep track of connected peers.
/// TODO: Maybe merge with connection_monitor.rs
struct ConnectionsInfo {
    authority_key_to_index: BTreeMap<NetworkPublicKey, AuthorityIndex>,
}

impl ConnectionsInfo {
    fn new(context: Arc<Context>) -> Self {
        let authority_key_to_index = context
            .committee
            .authorities()
            .map(|(index, authority)| (authority.network_key.clone(), index))
            .collect();
        Self {
            authority_key_to_index,
        }
    }

    fn authority_index(&self, key: &NetworkPublicKey) -> Option<AuthorityIndex> {
        self.authority_key_to_index.get(key).copied()
    }
}

/// Information about the client peer, set per connection.
#[derive(Clone, Debug)]
pub(crate) struct PeerInfo {
    pub(crate) authority_index: AuthorityIndex,
}

// Adapt MetricsCallbackMaker and MetricsResponseCallback to http.

/// Path prefix the consensus service is served under.
pub(crate) const CONSENSUS_SERVICE_PATH_PREFIX: &str = "/consensus.ConsensusService/";

/// Methods served by the consensus service, each recorded under its own metric
/// label.
const CONSENSUS_SERVICE_METHODS: &[&str] = &[
    "SubscribeBlockBundles",
    "FetchBlockHeaders",
    "FetchCommits",
    "FetchCommitsAndTransactions",
    "FetchLatestBlockHeaders",
    "GetLatestRounds",
    "FetchTransactions",
];

/// Label recorded for every path that is not a served method.
const UNKNOWN_ROUTE: &str = "unknown";

/// Method the service declares for backward compatibility and does no work
/// for. Admission answers it without reading its request body.
pub(crate) const DEPRECATED_METHOD: &str = "GetLatestRounds";

/// Status message returned for [`DEPRECATED_METHOD`].
pub(crate) const DEPRECATED_METHOD_MESSAGE: &str =
    "get_latest_rounds is deprecated and not supported";

/// Metric label for a request path: the name of the served method, or
/// `unknown`. Callers choose the path, so the label never derives from it.
fn route_label(path: &str) -> &'static str {
    path.strip_prefix(CONSENSUS_SERVICE_PATH_PREFIX)
        .and_then(|method| {
            CONSENSUS_SERVICE_METHODS
                .iter()
                .find(|served| **served == method)
                .copied()
        })
        .unwrap_or(UNKNOWN_ROUTE)
}

/// Error label for a failed HTTP status, `None` for a successful one.
fn response_error_type(response: &http::response::Parts) -> Option<String> {
    (!response.status.is_success()).then(|| response.status.to_string())
}

impl MakeCallbackHandler for MetricsCallbackMaker {
    type Handler = MetricsResponseCallback;

    fn make_handler(&self, request: &http::request::Parts) -> Self::Handler {
        self.handle_request(route_label(request.uri.path()))
    }
}

impl ResponseHandler for MetricsResponseCallback {
    fn on_response(&mut self, response: &http::response::Parts) {
        MetricsResponseCallback::on_response(self, response_error_type(response).as_deref())
    }

    fn on_error<E>(&mut self, err: &E) {
        MetricsResponseCallback::on_error(self, err)
    }

    fn on_body_chunk<B>(&mut self, chunk: &B)
    where
        B: bytes::Buf,
    {
        // Body data is `Bytes`, so the first chunk is the whole buffer.
        debug_assert_eq!(chunk.chunk().len(), chunk.remaining());
        self.on_chunk(chunk.chunk());
    }

    fn on_end_of_stream(&mut self, _trailers: Option<&http::HeaderMap>) {
        MetricsResponseCallback::on_end_of_stream(self);
    }
}

/// Network message types.
#[derive(Clone, prost::Message)]
pub(crate) struct SubscribeBlockBundlesRequest {
    #[prost(uint32, tag = "1")]
    last_received_round: Round,
}

#[derive(Clone, prost::Message)]
pub(crate) struct SubscribeBlockBundlesResponse {
    #[prost(bytes = "bytes", tag = "1")]
    serialized_block_bundle: Bytes,
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchBlockHeadersRequest {
    #[prost(bytes = "vec", repeated, tag = "1")]
    block_refs: Vec<Vec<u8>>,
    // The highest accepted round per authority. The vector represents the round for each authority
    // and its length should be the same as the committee size.
    #[prost(uint32, repeated, tag = "2")]
    highest_accepted_rounds: Vec<Round>,
}

impl EntryLimit for FetchBlockHeadersRequest {
    // A client asks for at most its own header cap, plus one entry for the
    // whole rounds vector.
    const MAX_ENTRIES: usize = HEADERS_PER_FETCH_CEILING + 1;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_REQUEST;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchBlockHeadersResponse {
    #[prost(bytes = "bytes", repeated, tag = "1")]
    vec_serialized_block_header: Vec<Bytes>,
}

impl EntryLimit for FetchBlockHeadersResponse {
    const MAX_ENTRIES: usize = HEADERS_PER_FETCH_CEILING;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_RESPONSE;
}

#[allow(unused)]
#[derive(Clone, prost::Message)]
pub(crate) struct FetchBlocksRequest {
    #[prost(bytes = "vec", repeated, tag = "1")]
    block_refs: Vec<Vec<u8>>,
    // The highest accepted round per authority. The vector represents the round for each authority
    // and its length should be the same as the committee size.
    #[prost(uint32, repeated, tag = "2")]
    highest_accepted_rounds: Vec<Round>,
}

#[allow(unused)]
#[derive(Clone, prost::Message)]
pub(crate) struct FetchBlocksResponse {
    #[prost(bytes = "bytes", repeated, tag = "1")]
    vec_serialized_blocks: Vec<Bytes>,
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchCommitsRequest {
    #[prost(uint32, tag = "1")]
    start: CommitIndex,
    #[prost(uint32, tag = "2")]
    end: CommitIndex,
}

impl EntryLimit for FetchCommitsRequest {
    const MAX_ENTRIES: usize = NO_ENTRY_LIMIT;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_REQUEST;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchCommitsResponse {
    // Serialized consecutive Commit.
    #[prost(bytes = "bytes", repeated, tag = "1")]
    commits: Vec<Bytes>,
    // Serialized SignedBlockHeader that certify the last commit from above.
    #[prost(bytes = "bytes", repeated, tag = "2")]
    certifier_block_headers: Vec<Bytes>,
}

/// Maximum number of certifier headers in a commit-sync response, for any
/// committee.
const MAX_CERTIFIER_HEADERS_PER_FETCH: usize =
    MAX_COMMITTEE_SIZE * MAX_COMMIT_VOTE_HEADERS_PER_AUTHORITY;

impl EntryLimit for FetchCommitsResponse {
    // Regular sync returns at most the requested range of commits.
    const MAX_ENTRIES: usize = COMMITS_PER_FETCH_CEILING + MAX_CERTIFIER_HEADERS_PER_FETCH;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_RESPONSE;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchCommitsAndTransactionsRequest {
    #[prost(uint32, tag = "1")]
    start: CommitIndex,
    #[prost(uint32, tag = "2")]
    end: CommitIndex,
}

impl EntryLimit for FetchCommitsAndTransactionsRequest {
    const MAX_ENTRIES: usize = NO_ENTRY_LIMIT;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_REQUEST;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchCommitsAndTransactionsResponse {
    // Serialized consecutive Commit (sent in first chunk).
    #[prost(bytes = "bytes", repeated, tag = "1")]
    commits: Vec<Bytes>,
    // Serialized SignedBlockHeader that certify the last commit (sent in first chunk).
    #[prost(bytes = "bytes", repeated, tag = "2")]
    certifier_block_headers: Vec<Bytes>,
    // Serialized transactions as SerializedTransactionsV2 (sent in transaction chunks).
    // Each entry contains both the TransactionRef and the actual transaction data.
    #[prost(bytes = "bytes", repeated, tag = "3")]
    transactions: Vec<Bytes>,
}

impl EntryLimit for FetchCommitsAndTransactionsResponse {
    // The three fields together. Fast sync returns up to twice the requested
    // range of commits, and the server fills a transaction message up to
    // `MAX_FETCH_RESPONSE_BYTES` with entries of at least one `TransactionRef`
    // each, so raising that constant needs this ceiling raised a release first.
    const MAX_ENTRIES: usize = 2 * COMMITS_PER_FETCH_CEILING
        + MAX_CERTIFIER_HEADERS_PER_FETCH
        + MAX_FETCH_RESPONSE_BYTES / SERIALIZED_TRANSACTION_REF_BYTES;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_RESPONSE;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchLatestBlockHeadersRequest {
    #[prost(uint32, repeated, tag = "1")]
    authorities: Vec<u32>,
}

impl EntryLimit for FetchLatestBlockHeadersRequest {
    const MAX_ENTRIES: usize = NO_ENTRY_LIMIT;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_REQUEST;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchLatestBlockHeadersResponse {
    #[prost(bytes = "bytes", repeated, tag = "1")]
    vec_serialized_block_header: Vec<Bytes>,
}

impl EntryLimit for FetchLatestBlockHeadersResponse {
    // One header per requested authority, and a server refuses a request
    // naming more authorities than its committee.
    const MAX_ENTRIES: usize = MAX_COMMITTEE_SIZE;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_RESPONSE;
}

#[derive(Clone, prost::Message)]
pub(crate) struct GetLatestRoundsRequest {}

#[derive(Clone, prost::Message)]
pub(crate) struct GetLatestRoundsResponse {
    // Highest received round per authority.
    #[prost(uint32, repeated, tag = "1")]
    highest_received: Vec<u32>,
    // Highest accepted round per authority.
    #[prost(uint32, repeated, tag = "2")]
    highest_accepted: Vec<u32>,
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchTransactionsRequest {
    // BCS-serialized `TransactionRef`s.
    #[prost(bytes = "vec", repeated, tag = "1")]
    transaction_refs: Vec<Vec<u8>>,
}

impl EntryLimit for FetchTransactionsRequest {
    const MAX_ENTRIES: usize = TRANSACTIONS_PER_FETCH_CEILING;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_REQUEST;
}

#[derive(Clone, prost::Message)]
pub(crate) struct FetchTransactionsResponse {
    #[prost(bytes = "bytes", repeated, tag = "1")]
    vec_serialized_transactions: Vec<Bytes>,
}

impl EntryLimit for FetchTransactionsResponse {
    const MAX_ENTRIES: usize = TRANSACTIONS_PER_FETCH_CEILING;
    const REFUSAL: &'static str = TOO_MANY_ENTRIES_IN_RESPONSE;
}

/// Packs the commits and certifier headers of a fast commit-sync response into
/// messages of at most `chunk_limit` bytes, unless a single commit is larger.
/// The commits come first, in order. The headers are added to the last commit
/// message if they fit there, and are sent in a message of their own
/// otherwise.
fn commit_and_header_messages(
    commits: Vec<Bytes>,
    certifier_block_headers: Vec<Bytes>,
    chunk_limit: usize,
) -> Vec<FetchCommitsAndTransactionsResponse> {
    let mut messages: Vec<FetchCommitsAndTransactionsResponse> = chunk_data(commits, chunk_limit)
        .into_iter()
        .map(|commits| FetchCommitsAndTransactionsResponse {
            commits,
            ..Default::default()
        })
        .collect();
    let headers_size: usize = certifier_block_headers.iter().map(Bytes::len).sum();
    match messages.last_mut() {
        Some(last)
            if last.commits.iter().map(Bytes::len).sum::<usize>() + headers_size <= chunk_limit =>
        {
            last.certifier_block_headers = certifier_block_headers;
        }
        _ => messages.push(FetchCommitsAndTransactionsResponse {
            certifier_block_headers,
            ..Default::default()
        }),
    }
    messages
}

// Splits a list of byte sequences into chunks where each chunk's total size
// does not exceed the specified `chunk_limit`.
// Returns a vector of chunks, each being a vector of `Bytes`.
pub(crate) fn chunk_data(data: Vec<Bytes>, chunk_limit: usize) -> Vec<Vec<Bytes>> {
    let mut chunks = vec![];
    let mut chunk = vec![];
    let mut chunk_size = 0;
    for piece in data.into_iter() {
        let piece_size = piece.len();
        if !chunk.is_empty() && chunk_size + piece_size > chunk_limit {
            chunks.push(chunk);
            chunk = vec![];
            chunk_size = 0;
        }
        chunk.push(piece);
        chunk_size += piece_size;
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use bytes::Bytes;
    use futures::{StreamExt as _, stream};
    use parking_lot::Mutex;
    use starfish_config::{AuthorityIndex, Committee, HEADERS_PER_FETCH_CEILING};

    use super::{
        CONSENSUS_SERVICE_METHODS, CONSENSUS_SERVICE_PATH_PREFIX, ChannelPool, ChunkStream,
        FetchBlockHeadersResponse, FetchCommitsAndTransactionsResponse, FetchTransactionsResponse,
        TonicClient, TonicManager, UNKNOWN_ROUTE, collect_block_headers,
        collect_commits_and_transactions, collect_transactions, commit_and_header_messages,
        max_fetch_block_headers_response_bytes, max_fetch_transactions_response_bytes,
        max_serialized_transactions_entry_bytes, route_label,
    };
    use crate::{
        block_header::max_signed_block_header_bytes,
        block_verifier::{MAX_BCS_LENGTH_PREFIX_BYTES, serialized_transactions_size_limit},
        commit::{CommitRange, max_commit_bytes},
        commit_syncer::CommitSyncType,
        context::Context,
        error::ConsensusError,
        misbehavior_store::MisbehaviorStore,
        network::test_network::TestService,
        transaction_ref::SERIALIZED_TRANSACTION_REF_BYTES,
    };

    fn chunk(commits: usize, transactions: usize) -> FetchCommitsAndTransactionsResponse {
        FetchCommitsAndTransactionsResponse {
            // Sized for four transaction references, since the transaction
            // count is derived from the commit bytes.
            commits: vec![Bytes::from(vec![0u8; 4 * SERIALIZED_TRANSACTION_REF_BYTES]); commits],
            certifier_block_headers: vec![],
            transactions: vec![Bytes::from_static(b"transaction"); transactions],
        }
    }

    /// Wide enough for the tests below to trip the cap each one exercises.
    fn requested_range() -> CommitRange {
        (1..=10).into()
    }

    fn commit_chunk(commit_bytes: usize) -> FetchCommitsAndTransactionsResponse {
        FetchCommitsAndTransactionsResponse {
            commits: vec![Bytes::from(vec![0u8; commit_bytes])],
            certifier_block_headers: vec![],
            transactions: vec![],
        }
    }

    /// Reads transaction chunks to their end, returning the entries and the
    /// error that ended them, if any.
    async fn read_to_end(mut transactions: ChunkStream) -> (Vec<Bytes>, Option<ConsensusError>) {
        let mut entries = Vec::new();
        while let Some(chunk) = transactions.next().await {
            match chunk {
                Ok(chunk) => entries.extend(chunk),
                Err(error) => return (entries, Some(error)),
            }
        }
        (entries, None)
    }

    /// Commits arriving after the first transactions are rejected, since every
    /// server sends all commits first.
    #[tokio::test]
    async fn commits_after_transactions_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let out_of_order = stream::iter([Ok(chunk(1, 1)), Ok(chunk(1, 0))]);

        let response =
            collect_commits_and_transactions(&context, peer, &requested_range(), out_of_order)
                .await
                .expect("the commits ahead of the transactions are within the caps");
        let (transactions, error) = read_to_end(response.transactions).await;

        assert_eq!(response.commits.len(), 1);
        assert_eq!(transactions.len(), 1);
        assert!(matches!(
            error,
            Some(ConsensusError::CommitDataAfterTransactions { .. })
        ));
    }

    /// Nothing follows the error that ends the transaction chunks, even when
    /// the peer keeps sending.
    #[tokio::test]
    async fn an_error_is_the_last_transaction_chunk() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let oversized = FetchCommitsAndTransactionsResponse {
            transactions: vec![Bytes::from(vec![
                0u8;
                max_serialized_transactions_entry_bytes(
                    &context
                ) + 1
            ])],
            ..Default::default()
        };
        let responses = stream::iter([Ok(chunk(1, 0)), Ok(oversized), Ok(chunk(0, 1))]);

        let response =
            collect_commits_and_transactions(&context, peer, &requested_range(), responses)
                .await
                .expect("the commits are within the caps");
        let chunks: Vec<_> = response.transactions.collect().await;

        assert!(matches!(
            chunks.as_slice(),
            [Err(ConsensusError::SerializedTransactionsTooLarge { .. })]
        ));
    }

    /// Certifier headers are added to the last commit message if they fit
    /// there, and are sent in a message of their own otherwise, so no message
    /// exceeds the limit.
    #[test]
    fn certifier_headers_are_added_to_the_last_commit_message_if_they_fit() {
        let commits = vec![Bytes::from(vec![0u8; 4]); 5];
        let headers = vec![Bytes::from(vec![1u8; 3]); 2];
        let message_sizes = |messages: &[FetchCommitsAndTransactionsResponse]| {
            messages
                .iter()
                .map(|message| {
                    message
                        .commits
                        .iter()
                        .chain(&message.certifier_block_headers)
                        .map(Bytes::len)
                        .sum::<usize>()
                })
                .collect::<Vec<_>>()
        };

        // The last commit message holds 4 bytes, leaving room for the 6 header
        // bytes under a limit of 10.
        let messages = commit_and_header_messages(commits.clone(), headers.clone(), 10);
        assert_eq!(message_sizes(&messages), vec![8, 8, 10]);
        assert_eq!(messages[2].certifier_block_headers, headers);

        // Under a limit of 9 they no longer fit there.
        let messages = commit_and_header_messages(commits, headers.clone(), 9);
        assert_eq!(message_sizes(&messages), vec![8, 8, 4, 6]);
        assert!(messages[3].commits.is_empty());
        assert_eq!(messages[3].certifier_block_headers, headers);
    }

    /// A commit can reference one transaction per 37 bytes it occupies, so a
    /// peer sending more entries than its commits account for is rejected.
    #[tokio::test]
    async fn transactions_past_what_the_commits_reference_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let flood = stream::iter([
            Ok(commit_chunk(SERIALIZED_TRANSACTION_REF_BYTES)),
            Ok(chunk(0, 2)),
        ]);

        let response = collect_commits_and_transactions(&context, peer, &requested_range(), flood)
            .await
            .expect("the commits are within the caps");
        let (_transactions, error) = read_to_end(response.transactions).await;

        assert!(matches!(
            error,
            Some(ConsensusError::TooManyFetchedTransactionsReturned(_))
        ));
    }

    /// Entries the received commits account for are collected in full.
    #[tokio::test]
    async fn transactions_within_what_the_commits_reference_are_collected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let full = stream::iter([
            Ok(commit_chunk(2 * SERIALIZED_TRANSACTION_REF_BYTES)),
            Ok(chunk(0, 2)),
        ]);

        let response = collect_commits_and_transactions(&context, peer, &requested_range(), full)
            .await
            .expect("a response the commits account for is kept");
        let (transactions, error) = read_to_end(response.transactions).await;

        assert_eq!(response.commits.len(), 1);
        assert_eq!(transactions.len(), 2);
        assert!(error.is_none());
    }

    fn header_chunk(headers: usize, bytes_each: usize) -> FetchBlockHeadersResponse {
        FetchBlockHeadersResponse {
            vec_serialized_block_header: vec![Bytes::from(vec![0u8; bytes_each]); headers],
        }
    }

    /// A peer returning more headers than the fetch asked for is rejected
    /// while the response is still streaming, before its chunks are kept.
    #[tokio::test]
    async fn headers_past_the_requested_count_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let flood = stream::iter([Ok(header_chunk(2, 6)), Ok(header_chunk(2, 6))]);

        let result = collect_block_headers(&context, peer, flood, 3, true).await;

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyFetchedHeadersReturned {
                requested: 3,
                received: 4,
                ..
            })
        ));
    }

    /// A response of maximum-size headers, one per requested reference, fits
    /// the budget.
    #[tokio::test]
    async fn maximal_headers_at_the_requested_count_are_collected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let header_bytes = max_signed_block_header_bytes(context.committee.size());
        let maximal = stream::iter([
            Ok(header_chunk(2, header_bytes)),
            Ok(header_chunk(1, header_bytes)),
        ]);

        let headers = collect_block_headers(&context, peer, maximal, 3, true)
            .await
            .expect("a maximal honest response is kept");

        assert_eq!(headers.len(), 3);
    }

    /// One header per requested reference is still collected in full.
    #[tokio::test]
    async fn headers_at_the_requested_count_are_collected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let full = stream::iter([Ok(header_chunk(2, 6)), Ok(header_chunk(1, 6))]);

        let headers = collect_block_headers(&context, peer, full, 3, true)
            .await
            .expect("a response at the requested count is kept");

        assert_eq!(headers.len(), 3);
    }

    fn transaction_chunk(transactions: usize, bytes_each: usize) -> FetchTransactionsResponse {
        FetchTransactionsResponse {
            vec_serialized_transactions: vec![Bytes::from(vec![0u8; bytes_each]); transactions],
        }
    }

    /// A peer returning more entries than the fetch asked for is rejected
    /// while the response is still streaming.
    #[tokio::test]
    async fn transactions_past_the_requested_count_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let flood = stream::iter([Ok(transaction_chunk(2, 6)), Ok(transaction_chunk(2, 6))]);

        let result = collect_transactions(&context, peer, flood, 3).await;

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyFetchedTransactionsReturned(_))
        ));
    }

    /// A response of maximum-size entries, one per requested reference, fits
    /// the budget.
    #[tokio::test]
    async fn maximal_transactions_at_the_requested_count_are_collected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let entry_bytes = max_serialized_transactions_entry_bytes(&context);
        let maximal = stream::iter([
            Ok(transaction_chunk(1, entry_bytes)),
            Ok(transaction_chunk(1, entry_bytes)),
        ]);

        let transactions = collect_transactions(&context, peer, maximal, 2)
            .await
            .expect("a maximal honest response is kept");

        assert_eq!(transactions.len(), 2);
    }

    /// One entry per requested reference is still collected in full.
    #[tokio::test]
    async fn transactions_at_the_requested_count_are_collected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let full = stream::iter([Ok(transaction_chunk(2, 6)), Ok(transaction_chunk(1, 6))]);

        let transactions = collect_transactions(&context, peer, full, 3)
            .await
            .expect("a response at the requested count is kept");

        assert_eq!(transactions.len(), 3);
    }

    /// An entry larger than a maximally full block's payload is rejected on
    /// arrival, naming the offending size.
    #[tokio::test]
    async fn oversized_transaction_entries_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let limit = max_serialized_transactions_entry_bytes(&context);
        let oversized = stream::iter([Ok(transaction_chunk(1, limit + 1))]);

        let result = collect_transactions(&context, peer, oversized, 2).await;

        assert!(matches!(
            result,
            Err(ConsensusError::SerializedTransactionsTooLarge { .. })
        ));
    }

    /// A chunk that overruns the byte budget is dropped instead of landing in
    /// the buffer first.
    #[tokio::test]
    async fn headers_past_the_byte_budget_are_not_kept() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let budget = max_fetch_block_headers_response_bytes(&context, 2, true);
        let overrunning =
            stream::iter([Ok(header_chunk(1, budget / 2)), Ok(header_chunk(1, budget))]);

        let headers = collect_block_headers(&context, peer, overrunning, 2, true)
            .await
            .expect("the chunks within the budget are kept");

        assert_eq!(headers.len(), 1);
    }

    /// A header-sync peer configured above our cap is honest: its gap-fill is
    /// kept up to our cap and the rest of the stream is left unread.
    #[tokio::test]
    async fn header_sync_keeps_a_larger_peer_cap_up_to_our_own() {
        let (mut context, _keys) = Context::new_for_test(4);
        context.parameters.max_headers_per_header_sync_fetch = 3;
        let peer = AuthorityIndex::new_for_test(1);
        let generous = stream::iter([
            Ok(header_chunk(2, 6)),
            Ok(header_chunk(2, 6)),
            Ok(header_chunk(2, 6)),
        ]);

        let headers = collect_block_headers(&context, peer, generous, 1, false)
            .await
            .expect("a peer above our cap is not at fault");

        // The chunk that reaches our cap is kept whole; the one after it is
        // never read.
        assert_eq!(headers.len(), 4);
    }

    /// No configuration allows a header-sync response past the ceiling, so a
    /// peer sending one is rejected.
    #[tokio::test]
    async fn header_sync_rejects_headers_past_the_ceiling() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let flood = stream::iter([Ok(header_chunk(HEADERS_PER_FETCH_CEILING + 1, 1))]);

        let result = collect_block_headers(&context, peer, flood, 1, false).await;

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyFetchedHeadersReturned {
                requested: HEADERS_PER_FETCH_CEILING,
                received,
                ..
            }) if received == HEADERS_PER_FETCH_CEILING + 1
        ));
    }

    /// A stream cut before the transactions start fails the fetch, including
    /// after commits and, from older servers, certifier headers arrived.
    #[tokio::test]
    async fn cut_before_the_transactions_fails_the_fetch() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let cut = || Err(tonic::Status::unknown("h2 protocol error"));
        let headers_first = FetchCommitsAndTransactionsResponse {
            certifier_block_headers: vec![Bytes::from_static(b"header")],
            ..chunk(2, 0)
        };
        for responses in [
            vec![cut()],
            vec![Ok(chunk(2, 0)), cut()],
            vec![Ok(headers_first), Ok(chunk(2, 0)), cut()],
        ] {
            let result = collect_commits_and_transactions(
                &context,
                peer,
                &requested_range(),
                stream::iter(responses),
            )
            .await;

            assert!(matches!(result, Err(ConsensusError::NetworkRequest(_))));
        }
    }

    /// A cut after the transactions started keeps the delivered chunks and
    /// returns the error alongside them, so the caller can attribute missing
    /// transactions to the connection instead of the peer's data.
    #[tokio::test]
    async fn cut_after_commits_keeps_the_delivered_chunks_and_the_error() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let cut = stream::iter([
            Ok(chunk(2, 0)),
            Ok(chunk(0, 3)),
            Err(tonic::Status::unknown("h2 protocol error")),
        ]);

        let response = collect_commits_and_transactions(&context, peer, &requested_range(), cut)
            .await
            .expect("a cut after commits arrived keeps them");
        let (transactions, stream_error) = read_to_end(response.transactions).await;

        assert_eq!(response.commits.len(), 2);
        assert_eq!(transactions.len(), 3);
        assert!(matches!(
            stream_error,
            Some(ConsensusError::NetworkRequest(_))
        ));
    }

    /// A stream that ends cleanly carries no error, so missing transactions
    /// stay attributable to the peer.
    #[tokio::test]
    async fn clean_end_carries_no_error() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let clean = stream::iter([Ok(chunk(2, 3))]);

        let response = collect_commits_and_transactions(&context, peer, &requested_range(), clean)
            .await
            .expect("a clean stream is kept in full");
        let (transactions, stream_error) = read_to_end(response.transactions).await;

        assert_eq!(response.commits.len(), 2);
        assert_eq!(transactions.len(), 3);
        assert!(stream_error.is_none());
    }

    /// A deadline reached mid-stream is reported as a timeout, so the caller
    /// can tell an expired request from a broken connection.
    #[tokio::test]
    async fn cut_by_the_deadline_reports_a_timeout() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let cut = stream::iter([
            Ok(chunk(2, 0)),
            Err(tonic::Status::deadline_exceeded("deadline")),
        ]);

        let result =
            collect_commits_and_transactions(&context, peer, &requested_range(), cut).await;

        assert!(matches!(
            result,
            Err(ConsensusError::NetworkRequestTimeout(_))
        ));
    }

    /// The commit cap comes from the requested range, so a response filling the
    /// whole extension a server with a larger batch size may add is accepted.
    #[tokio::test]
    async fn commits_up_to_twice_the_requested_range_are_kept() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let requested: CommitRange = (1..=4).into();
        let maximal = stream::iter([Ok(chunk(8, 0))]);

        let response = collect_commits_and_transactions(&context, peer, &requested, maximal)
            .await
            .expect("twice the requested range is within the cap");

        assert_eq!(response.commits.len(), 8);
    }

    /// One commit past twice the requested range is more than the extension
    /// can reach, so the response is rejected.
    #[tokio::test]
    async fn commits_past_twice_the_requested_range_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let requested: CommitRange = (1..=4).into();
        let flood = stream::iter([Ok(chunk(9, 0))]);

        let result = collect_commits_and_transactions(&context, peer, &requested, flood).await;

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyCommitsFromPeer {
                count: 9,
                limit: 8,
                ..
            })
        ));
    }

    /// A fetch response budget is the maximum number of entries the response
    /// may carry times the maximum entry size, whatever the local per-fetch
    /// caps are.
    #[tokio::test]
    async fn fetch_response_budgets_ignore_local_caps() {
        let (mut context, _keys) = Context::new_for_test(4);
        context.parameters.max_headers_per_commit_sync_fetch = 7;
        context.parameters.max_headers_per_header_sync_fetch = 11;
        context.parameters.max_transactions_per_commit_sync_fetch = 5;
        context
            .parameters
            .max_transactions_per_transaction_sync_fetch = 9;
        let committee_size = context.committee.size();
        let context = Arc::new(context);

        // Every entry is budgeted with the descriptor it occupies once collected.
        let header_entry = max_signed_block_header_bytes(committee_size) + size_of::<Bytes>();
        // Commit sync and live header sync are budgeted at the headers they
        // requested, since the server returns only those.
        assert_eq!(
            max_fetch_block_headers_response_bytes(&context, 3, true),
            3 * header_entry
        );
        // Periodic header sync is budgeted at the ceiling every configuration
        // respects, since the peer's gap-fill follows its own cap.
        assert_eq!(
            max_fetch_block_headers_response_bytes(&context, 3, false),
            HEADERS_PER_FETCH_CEILING * header_entry
        );
        // The transaction budget is one maximum-size entry per requested
        // reference, independent of the transaction caps above.
        assert_eq!(
            max_fetch_transactions_response_bytes(&context, 3),
            3 * (serialized_transactions_size_limit(&context)
                + SERIALIZED_TRANSACTION_REF_BYTES
                + MAX_BCS_LENGTH_PREFIX_BYTES
                + size_of::<Bytes>())
        );
    }

    /// A peer that opens a block subscription stream but never sends the
    /// request starting it is disconnected once the deadline expires, instead
    /// of holding a subscription slot and its connection state indefinitely.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn subscribe_without_request_hits_deadline() {
        use std::time::Duration;

        use futures::stream;
        use parking_lot::Mutex;
        use tonic::Request;

        use super::{SubscribeBlockBundlesRequest, TonicManager};
        use crate::network::test_network::TestService;

        const SUBSCRIBE_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let mut server_context = context.clone().with_authority_index(server_index);
        server_context.parameters.tonic.subscribe_request_timeout = SUBSCRIBE_REQUEST_TIMEOUT;
        let mut server = TonicManager::new(Arc::new(server_context), keys[0].0.clone());
        server
            .install_service(
                Arc::new(Mutex::new(TestService::new())),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let mut raw_client = client
            .get_client(server_index, Duration::from_secs(5))
            .await
            .unwrap();
        // A request stream that stays open without ever yielding the
        // subscription request.
        let request = Request::new(stream::pending::<SubscribeBlockBundlesRequest>());
        let status = tokio::time::timeout(
            SUBSCRIBE_REQUEST_TIMEOUT * 10,
            raw_client.subscribe_block_bundles(request),
        )
        .await
        .expect("server must not wait for the request past the deadline")
        .expect_err("subscription without a request must be rejected");

        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
    }

    /// The stripped prefix has to match the generated service name, otherwise
    /// every request lands on the `unknown` label.
    #[test]
    fn path_prefix_matches_the_generated_service_name() {
        use crate::network::tonic_gen::consensus_service_server;

        assert_eq!(
            CONSENSUS_SERVICE_PATH_PREFIX,
            format!("/{}/", consensus_service_server::SERVICE_NAME)
        );
    }

    #[test]
    fn served_methods_keep_their_own_label() {
        for method in CONSENSUS_SERVICE_METHODS {
            let path = format!("{CONSENSUS_SERVICE_PATH_PREFIX}{method}");
            assert_eq!(route_label(&path), *method);
        }
    }

    #[test]
    fn other_paths_share_the_unknown_label() {
        for path in [
            "/consensus.ConsensusService/NotAMethod",
            "/consensus.ConsensusService/fetchcommits",
            "/consensus.ConsensusService/FetchCommits/extra",
            "/consensus.ConsensusService/",
            "/consensus.ConsensusService",
            "/other.Service/FetchCommits",
            "/FetchCommits",
            "/",
            "",
        ] {
            assert_eq!(route_label(path), UNKNOWN_ROUTE, "path: {path}");
        }
    }

    /// Unknown method names under the service path still reach the metrics
    /// layer, so they all have to land on one label.
    #[tokio::test]
    async fn unknown_methods_share_one_metric_label() {
        use std::time::Duration;

        use http::uri::PathAndQuery;
        use parking_lot::Mutex;
        use prometheus_filtered::core::Collector;
        use tonic::{Request, client::Grpc};
        use tonic_prost::ProstCodec;

        use super::{Channel, FetchCommitsRequest, FetchCommitsResponse, TonicManager};
        use crate::network::test_network::TestService;

        const UNKNOWN_METHODS: usize = 128;

        /// Route label values a metric retains, sorted.
        fn routes(metric: &impl Collector) -> Vec<String> {
            let mut routes: Vec<String> = metric
                .collect()
                .iter()
                .flat_map(|family| family.get_metric())
                .map(|metric| metric.get_label()[0].value().to_string())
                .collect();
            routes.sort();
            routes
        }

        async fn call(grpc: &mut Grpc<Channel>, path: &str) -> Result<(), tonic::Status> {
            grpc.ready().await.expect("the channel stays connected");
            grpc.unary::<_, FetchCommitsResponse, _>(
                Request::new(FetchCommitsRequest { start: 1, end: 2 }),
                PathAndQuery::try_from(path).unwrap(),
                ProstCodec::default(),
            )
            .await
            .map(|_| ())
        }

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let server_context = Arc::new(context.clone().with_authority_index(server_index));
        let mut server = TonicManager::new(server_context.clone(), keys[0].0.clone());
        server
            .install_service(
                Arc::new(Mutex::new(TestService::new())),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();
        let channel = client
            .channel_pool
            .get_channel(
                client.network_keypair.clone(),
                server_index,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        let mut grpc = Grpc::new(channel);

        for i in 0..UNKNOWN_METHODS {
            let status = call(&mut grpc, &format!("/consensus.ConsensusService/Method{i}"))
                .await
                .expect_err("an unknown method is not implemented");
            assert_eq!(status.code(), tonic::Code::Unimplemented);
        }

        let inbound = &server_context.metrics.network_metrics.inbound;
        assert_eq!(routes(&inbound.requests), ["unknown"]);
        assert_eq!(routes(&inbound.inflight_requests), ["unknown"]);
        assert_eq!(routes(&inbound.request_latency), ["unknown"]);
        assert_eq!(
            inbound.requests.with_label_values(&["unknown"]).get(),
            UNKNOWN_METHODS as u64
        );

        // A served method keeps its own label, whether it answers or rejects.
        call(&mut grpc, "/consensus.ConsensusService/FetchCommits")
            .await
            .expect("the served method answers");
        let status = call(&mut grpc, "/consensus.ConsensusService/GetLatestRounds")
            .await
            .expect_err("the deprecated method rejects");
        assert_eq!(status.code(), tonic::Code::Unimplemented);

        // A path outside the service matches no route, so it never reaches the
        // layer.
        call(&mut grpc, "/other.Service/FetchCommits")
            .await
            .expect_err("a path outside the service is not served");

        assert_eq!(
            routes(&inbound.requests),
            ["FetchCommits", "GetLatestRounds", "unknown"]
        );
    }

    /// A caller queued behind another caller's connection attempt still gives
    /// up by its own timeout.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn queued_connect_keeps_its_own_timeout() {
        use std::{net::TcpListener, time::Duration};

        use parking_lot::Mutex;

        use super::{TonicManager, to_socket_addr};
        use crate::network::test_network::TestService;

        let (context, keys) = Context::new_for_test(4);
        let peer = context.committee.to_authority_index(0).unwrap();
        // Never accepted, so the TLS handshake gets no answer and a connection
        // attempt hangs until its deadline.
        let _listener =
            TcpListener::bind(to_socket_addr(&context.committee.authority(peer).address).unwrap())
                .unwrap();
        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let long = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .channel_pool
                    .get_channel(
                        client.network_keypair.clone(),
                        peer,
                        Duration::from_secs(30),
                    )
                    .await
            }
        });
        // Let the long caller take the connect lock first.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let short = tokio::time::timeout(
            Duration::from_secs(5),
            client.channel_pool.get_channel(
                client.network_keypair.clone(),
                peer,
                Duration::from_millis(500),
            ),
        )
        .await
        .expect("the queued caller must give up by its own timeout");
        assert!(matches!(
            short,
            Err(ConsensusError::NetworkClientConnection(_))
        ));

        long.abort();
    }

    /// A pooled channel whose peer comes back without answering the TLS
    /// handshake fails each call once the connect timeout passes, instead of
    /// hanging, and connects again once the peer serves.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn pooled_channel_gives_up_on_a_peer_that_stalls_the_tls_handshake() {
        use std::{net::TcpListener, time::Duration};

        use parking_lot::Mutex;

        use super::{TonicManager, to_socket_addr};
        use crate::network::{NetworkClient as _, test_network::TestService};

        const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
        /// How long the test waits for a call before deciding that no deadline
        /// ended it. Far longer than `CONNECT_TIMEOUT`, so a slow machine does
        /// not fail the test.
        const GIVE_UP: Duration = Duration::from_secs(10);

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let server_context = Arc::new(context.clone().with_authority_index(server_index));
        let start_server = || {
            let mut server = TonicManager::new(server_context.clone(), keys[0].0.clone());
            let misbehavior_store = Arc::new(MisbehaviorStore::new(&server_context));
            async move {
                server
                    .install_service(Arc::new(Mutex::new(TestService::new())), misbehavior_store)
                    .await;
                server
            }
        };
        let mut server = start_server().await;

        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();
        client
            .channel_pool
            .get_channel(
                client.network_keypair.clone(),
                server_index,
                CONNECT_TIMEOUT,
            )
            .await
            .expect("the server is up");

        server.stop().await;
        // Never accepted, so the TLS handshake of the next connection attempt
        // gets no answer.
        let listener = TcpListener::bind(
            to_socket_addr(&context.committee.authority(server_index).address).unwrap(),
        )
        .unwrap();

        // The first call can still reach the closing connection and fail at
        // once. The second one has to connect again.
        for call in 1..=2 {
            let started = tokio::time::Instant::now();
            // A request timeout past `GIVE_UP`, so only the connect timeout
            // can end the call in time.
            let result = tokio::time::timeout(
                GIVE_UP,
                client.fetch_commits(server_index, (1..=2).into(), 2 * GIVE_UP),
            )
            .await
            .unwrap_or_else(|_| panic!("call {call} was still pending after {GIVE_UP:?}"));
            assert!(
                matches!(result, Err(ConsensusError::NetworkRequest(_))),
                "call {call} must fail, got {result:?}"
            );
            if call == 2 {
                assert!(
                    started.elapsed() >= CONNECT_TIMEOUT,
                    "call {call} failed after {:?}, before the connect timeout: {result:?}",
                    started.elapsed()
                );
            }
        }

        drop(listener);
        let _server = start_server().await;
        // Only a call makes the pooled channel connect; taking it from the
        // pool does not.
        tokio::time::timeout(
            GIVE_UP,
            client.fetch_commits(server_index, (1..=2).into(), GIVE_UP),
        )
        .await
        .unwrap_or_else(|_| panic!("the call was still pending after {GIVE_UP:?}"))
        .expect("the pooled channel connects again once the peer serves");
    }

    /// A header fetch whose request message never arrives is charged to its
    /// peer's budget from the moment its headers land, so a peer cannot stack
    /// pending decodes across connections. The slot is given back when the
    /// server-side request timeout cuts the stalled request.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_request_body_that_never_arrives_is_still_charged() {
        use std::time::Duration;

        use parking_lot::Mutex;

        use super::{FetchBlockHeadersRequest, FetchBlockHeadersResponse, TonicManager};
        use crate::network::test_network::TestService;

        const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

        async fn header_fetch(
            client: &TonicClient,
            peer: AuthorityIndex,
        ) -> Result<tonic::Response<tonic::Streaming<FetchBlockHeadersResponse>>, tonic::Status>
        {
            stalled_call::<FetchBlockHeadersRequest, _>(
                client,
                peer,
                &format!("{CONSENSUS_SERVICE_PATH_PREFIX}FetchBlockHeaders"),
            )
            .await
        }

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let mut server_context = context.clone().with_authority_index(server_index);
        server_context
            .parameters
            .tonic
            .admission
            .max_header_fetches_per_peer = 1;
        server_context.parameters.tonic.request_timeout = REQUEST_TIMEOUT;
        let server_context = Arc::new(server_context);
        let mut server = TonicManager::new(server_context.clone(), keys[0].0.clone());
        server
            .install_service(
                Arc::new(Mutex::new(TestService::new())),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        let client_for = |authority: usize| {
            let client_context =
                Arc::new(context.clone().with_authority_index(
                    context.committee.to_authority_index(authority).unwrap(),
                ));
            TonicManager::<Mutex<TestService>>::new(client_context, keys[authority].0.clone())
                .client()
        };
        // Two clients for one authority, so each opens its own connection.
        let first = client_for(1);
        let second = client_for(1);
        let other_peer = client_for(2);

        let in_use = server_context
            .metrics
            .network_metrics
            .admission_in_use
            .with_label_values(&["header_fetch"]);
        let settles_at = async |count: i64| {
            for _ in 0..500 {
                if in_use.get() == count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("admitted header fetches stayed at {}", in_use.get());
        };

        let held = tokio::spawn(async move { header_fetch(&first, server_index).await });
        settles_at(1).await;

        let Err(status) =
            tokio::time::timeout(REQUEST_TIMEOUT / 2, header_fetch(&second, server_index))
                .await
                .expect("the server must answer without waiting for the request body")
        else {
            panic!("the peer holds its only header-fetch slot");
        };
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);

        // Another authority has its own budget.
        let other = tokio::spawn(async move { header_fetch(&other_peer, server_index).await });
        settles_at(2).await;

        // Both stalled requests give their slot back when the timeout cuts them.
        settles_at(0).await;
        assert_eq!(
            held.await.unwrap().unwrap_err().code(),
            tonic::Code::DeadlineExceeded
        );
        assert_eq!(
            other.await.unwrap().unwrap_err().code(),
            tonic::Code::DeadlineExceeded
        );
    }

    /// A request whose message never arrives is cut by the request-message
    /// deadline long before the fallback request timeout, and the peer's slot
    /// serves a complete request right after.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_request_message_that_never_arrives_is_cut_by_its_deadline() {
        use std::time::{Duration, Instant};

        use parking_lot::Mutex;

        use super::{FetchBlockHeadersRequest, FetchBlockHeadersResponse, TonicManager};
        use crate::network::{NetworkClient as _, test_network::TestService};

        const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let mut server_context = context.clone().with_authority_index(server_index);
        server_context
            .parameters
            .tonic
            .admission
            .max_header_fetches_per_peer = 1;
        server_context.parameters.tonic.request_timeout = REQUEST_TIMEOUT;
        let server_context = Arc::new(server_context);
        let mut server = TonicManager::new(server_context.clone(), keys[0].0.clone());
        server
            .install_service(
                Arc::new(Mutex::new(TestService::new())),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let started = Instant::now();
        let status = stalled_call::<FetchBlockHeadersRequest, FetchBlockHeadersResponse>(
            &client,
            server_index,
            &format!("{CONSENSUS_SERVICE_PATH_PREFIX}FetchBlockHeaders"),
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
        assert!(
            started.elapsed() < REQUEST_TIMEOUT / 2,
            "the request-message deadline must cut the request, not the request timeout"
        );

        // The cut request gives its slot back once its error response is
        // written; with one slot per peer, a complete request is then served.
        let in_use = server_context
            .metrics
            .network_metrics
            .admission_in_use
            .with_label_values(&["header_fetch"]);
        for _ in 0..500 {
            if in_use.get() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(in_use.get(), 0, "the cut request must release its slot");
        client
            .fetch_block_headers(server_index, vec![], vec![], Duration::from_secs(5))
            .await
            .expect("the peer's only header-fetch slot must be free again");
    }

    /// A response the peer never reads gives up the node-wide commit-fetch slot
    /// and its contents at the send deadline, while the peer's own slot stays
    /// charged until the peer finally reads and the stream is reset.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn an_unread_response_gives_up_its_shared_slot_at_the_deadline() {
        use std::time::Duration;

        use bytes::Bytes;
        use parking_lot::Mutex;

        use super::{
            FetchCommitsAndTransactionsRequest, FetchCommitsAndTransactionsResponse, TonicManager,
        };
        use crate::network::test_network::TestService;

        const SEND_TIMEOUT: Duration = Duration::from_secs(4);

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let mut server_context = context.clone().with_authority_index(server_index);
        server_context
            .parameters
            .tonic
            .admission
            .max_commit_fetches_total = 1;
        let server_context = Arc::new(server_context);
        let mut service = TestService::new();
        // Larger than the client's window below, so the server stalls on it.
        service.fetch_commits_and_transactions_chunks =
            vec![Ok(vec![Bytes::from(vec![0u8; 1 << 20])])];
        let mut server = TonicManager::new(server_context.clone(), keys[0].0.clone());
        server.send_timeout = SEND_TIMEOUT;
        server
            .install_service(
                Arc::new(Mutex::new(service)),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        let mut client_context = context
            .clone()
            .with_authority_index(context.committee.to_authority_index(1).unwrap());
        // A small window, so little of the response is in flight before the
        // client reads.
        client_context.parameters.tonic.connection_buffer_size = 128 << 10;
        let client =
            TonicManager::<Mutex<TestService>>::new(Arc::new(client_context), keys[1].0.clone())
                .client();
        let path = format!("{CONSENSUS_SERVICE_PATH_PREFIX}FetchCommitsAndTransactions");
        let fetch = || {
            unread_call::<_, FetchCommitsAndTransactionsResponse>(
                &client,
                server_index,
                &path,
                FetchCommitsAndTransactionsRequest { start: 0, end: 0 },
            )
        };
        let metrics = &server_context.metrics.network_metrics;
        let in_use = metrics
            .admission_in_use
            .with_label_values(&["commit_fetch"]);
        let reclaimed = metrics
            .admission_reclaimed
            .with_label_values(&["commit_fetch"]);
        let settles = async |what: &str, holds: &dyn Fn() -> bool| {
            for _ in 0..500 {
                if holds() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("{what}");
        };

        // The peer's first fetch is outside the shared budget; its second takes
        // the whole budget.
        let first = fetch().await.expect("the first fetch is admitted");
        let second = fetch().await.expect("the second fetch is admitted");
        settles("the unread fetches are not counted in use", &|| {
            in_use.get() == 2
        })
        .await;
        // The peer's third fetch needs the shared budget, which the second
        // unread response holds.
        let refused = fetch().await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
        assert_eq!(refused.message(), "all-peers commit_fetch limit reached");

        // At the deadline the shared budget is free again; the peer's own slots
        // are not.
        settles("the unread responses were not reclaimed", &|| {
            reclaimed.get() == 2
        })
        .await;
        assert_eq!(in_use.get(), 2);
        let admitted = fetch().await.expect("the shared budget is free again");
        assert_eq!(in_use.get(), 3);
        // Dropped before its own deadline, so it is not reclaimed.
        drop(admitted);

        // Reading an abandoned response fails with the deadline before its
        // payload arrives, and only that ends the stream and releases the
        // peer's slot.
        for unread in [first, second] {
            let mut unread = unread.into_inner();
            let read_to_the_end = async {
                while let Some(response) = unread.message().await? {
                    assert!(
                        response.transactions.is_empty(),
                        "the reclaimed payload must not arrive"
                    );
                }
                Ok::<(), tonic::Status>(())
            }
            .await;
            assert_eq!(
                read_to_the_end
                    .expect_err("reading a reclaimed response must fail")
                    .code(),
                tonic::Code::DeadlineExceeded
            );
        }
        settles("the ended streams keep their slots", &|| in_use.get() == 0).await;
        // The deadline fired once for each response that was never read.
        tokio::time::sleep(SEND_TIMEOUT).await;
        assert_eq!(reclaimed.get(), 2);
    }

    /// Sent through the tonic server and client, a fast commit-sync response
    /// arrives as its commits and certifier headers, then each transaction
    /// chunk as a separate message. A server error after some chunks arrives
    /// as the last item.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_fast_sync_response_arrives_chunk_by_chunk() {
        use std::time::Duration;

        use bytes::Bytes;
        use parking_lot::Mutex;

        use super::TonicManager;
        use crate::network::{NetworkClient as _, test_network::TestService};

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        // Sized for four transaction references each, so the requester accepts
        // up to eight entries.
        let commits = vec![Bytes::from(vec![1u8; 4 * SERIALIZED_TRANSACTION_REF_BYTES]); 2];
        let headers = vec![Bytes::from_static(b"header")];
        let chunks = vec![
            vec![Bytes::from_static(b"first"), Bytes::from_static(b"second")],
            vec![Bytes::from_static(b"third")],
            vec![Bytes::from_static(b"fourth")],
        ];
        let mut service = TestService::new();
        service.fetch_commits_and_transactions_commits = commits.clone();
        service.fetch_commits_and_transactions_certifier_block_headers = headers.clone();
        service.fetch_commits_and_transactions_chunks = chunks
            .iter()
            .cloned()
            .map(Ok)
            .chain([Err(ConsensusError::Shutdown)])
            .collect();
        let mut server = TonicManager::new(
            Arc::new(context.clone().with_authority_index(server_index)),
            keys[0].0.clone(),
        );
        server
            .install_service(
                Arc::new(Mutex::new(service)),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;
        let client = TonicManager::<Mutex<TestService>>::new(
            Arc::new(
                context
                    .clone()
                    .with_authority_index(context.committee.to_authority_index(1).unwrap()),
            ),
            keys[1].0.clone(),
        )
        .client();

        let response = client
            .fetch_commits_and_transactions(server_index, (1..=2).into(), Duration::from_secs(5))
            .await
            .expect("the commits and headers are within the caps");
        assert_eq!(response.commits, commits);
        assert_eq!(response.certifier_block_headers, headers);

        let received: Vec<_> = response.transactions.collect().await;
        assert_eq!(received.len(), chunks.len() + 1);
        for (received, sent) in received.iter().zip(&chunks) {
            assert_eq!(received.as_ref().unwrap(), sent);
        }
        assert!(matches!(
            received.last(),
            Some(Err(ConsensusError::NetworkRequest(_)))
        ));
    }

    /// Sent through the tonic server and client, a header response at the
    /// ceiling arrives whole, and one past it is refused while it is decoded
    /// and charged to the peer.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_header_response_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use super::{FetchBlockHeadersRequest, TOO_MANY_ENTRIES_IN_RESPONSE};
        use crate::network::NetworkClient as _;

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, _) = serve(service.clone()).await;
        // Header sync, which accepts any peer's response up to the ceiling.
        let fetch =
            || client.fetch_block_headers(server_index, vec![], vec![0; 4], Duration::from_secs(5));

        // Empty headers, which the server sends as a single message.
        service.lock().fetch_block_headers_response = vec![Bytes::new(); HEADERS_PER_FETCH_CEILING];
        let headers = fetch().await.expect("a response at the ceiling is kept");
        assert_eq!(headers.len(), HEADERS_PER_FETCH_CEILING);

        service.lock().fetch_block_headers_response =
            vec![Bytes::new(); HEADERS_PER_FETCH_CEILING + 1];
        let mut stub = client
            .get_client(server_index, Duration::from_secs(5))
            .await
            .unwrap();
        let mut stream = stub
            .fetch_block_headers(FetchBlockHeadersRequest {
                block_refs: vec![],
                highest_accepted_rounds: vec![0; 4],
            })
            .await
            .unwrap()
            .into_inner();
        let status = stream.message().await.unwrap_err();
        assert_eq!(status.message(), TOO_MANY_ENTRIES_IN_RESPONSE);
        assert!(matches!(
            fetch().await,
            Err(ConsensusError::TooManyFetchedHeadersReturned {
                requested: HEADERS_PER_FETCH_CEILING,
                received,
                ..
            }) if received == HEADERS_PER_FETCH_CEILING + 1
        ));
    }

    /// A request for more headers than the ceiling is refused while the server
    /// decodes it, so the service never sees it, and the server charges
    /// the requester. The requester gets a network error, which it does not
    /// charge to the server. A request above the server's own cap but within the
    /// ceiling is served and not charged.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_header_request_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use super::{FetchBlockHeadersRequest, TOO_MANY_ENTRIES_IN_REQUEST};
        use crate::{block_header::BlockRef, network::NetworkClient as _};

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, misbehavior_store) = serve(service.clone()).await;
        let faults_of_client = || misbehavior_store.in_memory_faulty_blocks_unprovable()[1];
        let path = format!("{CONSENSUS_SERVICE_PATH_PREFIX}FetchBlockHeaders");
        let fetch = |block_refs: usize| {
            unread_call::<_, FetchBlockHeadersResponse>(
                &client,
                server_index,
                &path,
                FetchBlockHeadersRequest {
                    block_refs: vec![vec![]; block_refs],
                    highest_accepted_rounds: vec![0; 4],
                },
            )
        };

        let served = fetch(HEADERS_PER_FETCH_CEILING)
            .await
            .expect("a request at the ceiling is served");
        assert!(served.into_inner().message().await.unwrap().is_none());
        assert_eq!(service.lock().handle_fetch_block_headers.len(), 1);
        assert_eq!(faults_of_client(), 0);

        let status = match fetch(HEADERS_PER_FETCH_CEILING + 1).await {
            Err(status) => status,
            Ok(response) => response.into_inner().message().await.unwrap_err(),
        };
        assert_eq!(status.code(), tonic::Code::OutOfRange);
        assert_eq!(status.message(), TOO_MANY_ENTRIES_IN_REQUEST);
        assert_eq!(faults_of_client(), 1);
        let refused = client
            .fetch_block_headers(
                server_index,
                vec![BlockRef::MIN; HEADERS_PER_FETCH_CEILING + 1],
                vec![0; 4],
                Duration::from_secs(5),
            )
            .await;
        assert!(matches!(refused, Err(ConsensusError::NetworkRequest(_))));
        assert_eq!(service.lock().handle_fetch_block_headers.len(), 1);
        assert_eq!(faults_of_client(), 2);
    }

    /// Sent through the tonic server and client, a transaction response at the
    /// ceiling arrives whole, and one past it is refused while it is decoded
    /// and charged to the peer.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_transaction_response_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use starfish_config::TRANSACTIONS_PER_FETCH_CEILING;

        use super::{FetchTransactionsRequest, TOO_MANY_ENTRIES_IN_RESPONSE};
        use crate::{network::NetworkClient as _, transaction_ref::TransactionRef};

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, _) = serve(service.clone()).await;
        let requested = vec![TransactionRef::default(); TRANSACTIONS_PER_FETCH_CEILING];
        let fetch =
            || client.fetch_transactions(server_index, requested.clone(), Duration::from_secs(5));

        // Empty entries, which the server sends as a single message.
        service.lock().fetch_transactions_response =
            vec![Bytes::new(); TRANSACTIONS_PER_FETCH_CEILING];
        let transactions = fetch().await.expect("a response at the ceiling is kept");
        assert_eq!(transactions.len(), TRANSACTIONS_PER_FETCH_CEILING);

        service.lock().fetch_transactions_response =
            vec![Bytes::new(); TRANSACTIONS_PER_FETCH_CEILING + 1];
        let mut stub = client
            .get_client(server_index, Duration::from_secs(5))
            .await
            .unwrap();
        let mut stream = stub
            .fetch_transactions(FetchTransactionsRequest {
                transaction_refs: vec![],
            })
            .await
            .unwrap()
            .into_inner();
        let status = stream.message().await.unwrap_err();
        assert_eq!(status.message(), TOO_MANY_ENTRIES_IN_RESPONSE);
        assert!(matches!(
            fetch().await,
            Err(ConsensusError::TooManyFetchedTransactionsReturned(peer)) if peer == server_index
        ));
    }

    /// A request for more transactions than the ceiling is refused while the
    /// server decodes it, so the service never sees it, and the server charges
    /// the requester. The requester gets a network error, which it does not
    /// charge to the server. A request above the server's own cap but within the
    /// ceiling is served and not charged.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_transaction_request_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use starfish_config::TRANSACTIONS_PER_FETCH_CEILING;

        use super::{FetchTransactionsRequest, TOO_MANY_ENTRIES_IN_REQUEST};
        use crate::{network::NetworkClient as _, transaction_ref::TransactionRef};

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, misbehavior_store) = serve(service.clone()).await;
        let faults_of_client = || misbehavior_store.in_memory_faulty_blocks_unprovable()[1];
        let path = format!("{CONSENSUS_SERVICE_PATH_PREFIX}FetchTransactions");
        let fetch = |transaction_refs: usize| {
            unread_call::<_, FetchTransactionsResponse>(
                &client,
                server_index,
                &path,
                FetchTransactionsRequest {
                    transaction_refs: vec![vec![]; transaction_refs],
                },
            )
        };

        let served = fetch(TRANSACTIONS_PER_FETCH_CEILING)
            .await
            .expect("a request at the ceiling is served");
        assert!(served.into_inner().message().await.unwrap().is_none());
        assert_eq!(service.lock().handle_fetch_transactions.len(), 1);
        assert_eq!(faults_of_client(), 0);

        let status = match fetch(TRANSACTIONS_PER_FETCH_CEILING + 1).await {
            Err(status) => status,
            Ok(response) => response.into_inner().message().await.unwrap_err(),
        };
        assert_eq!(status.code(), tonic::Code::OutOfRange);
        assert_eq!(status.message(), TOO_MANY_ENTRIES_IN_REQUEST);
        assert_eq!(faults_of_client(), 1);
        let refused = client
            .fetch_transactions(
                server_index,
                vec![TransactionRef::default(); TRANSACTIONS_PER_FETCH_CEILING + 1],
                Duration::from_secs(5),
            )
            .await;
        assert!(matches!(refused, Err(ConsensusError::NetworkRequest(_))));
        assert_eq!(service.lock().handle_fetch_transactions.len(), 1);
        assert_eq!(faults_of_client(), 2);
    }

    /// Sent through the tonic server and client, a latest header response at
    /// the ceiling arrives whole, and one past it is refused while it is
    /// decoded and charged to the peer.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_latest_header_response_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use super::{
            EntryLimit, FetchLatestBlockHeadersRequest, FetchLatestBlockHeadersResponse,
            TOO_MANY_ENTRIES_IN_RESPONSE,
        };
        use crate::network::NetworkClient as _;

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, _) = serve(service.clone()).await;
        let ceiling = FetchLatestBlockHeadersResponse::MAX_ENTRIES;
        // The client accepts one header per requested authority.
        let fetch = || {
            client.fetch_latest_block_headers(
                server_index,
                vec![server_index; ceiling],
                Duration::from_secs(5),
            )
        };

        // Empty headers, which the server sends as a single message.
        service.lock().fetch_latest_block_headers_response = vec![Bytes::new(); ceiling];
        let headers = fetch().await.expect("a response at the ceiling is kept");
        assert_eq!(headers.len(), ceiling);

        service.lock().fetch_latest_block_headers_response = vec![Bytes::new(); ceiling + 1];
        let mut stub = client
            .get_client(server_index, Duration::from_secs(5))
            .await
            .unwrap();
        let mut stream = stub
            .fetch_latest_block_headers(FetchLatestBlockHeadersRequest {
                authorities: vec![0],
            })
            .await
            .unwrap()
            .into_inner();
        let status = stream.message().await.unwrap_err();
        assert_eq!(status.message(), TOO_MANY_ENTRIES_IN_RESPONSE);
        assert!(matches!(
            fetch().await,
            Err(ConsensusError::TooManyFetchedHeadersReturned {
                requested,
                received,
                ..
            }) if requested == ceiling && received == ceiling + 1
        ));
    }

    /// Sent through the tonic server and client, a regular commit-sync
    /// response at the ceiling arrives whole, and one past it is refused while
    /// it is decoded and charged to the peer.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_commit_response_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use super::{EntryLimit, FetchCommitsResponse};
        use crate::{
            commit::{Commit, CommitV1, TrustedCommit},
            network::NetworkClient as _,
        };

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, _) = serve(service.clone()).await;
        let ceiling = FetchCommitsResponse::MAX_ENTRIES;
        let empty_commits = |count| {
            vec![TrustedCommit::new_trusted(Commit::V1(CommitV1::default()), Bytes::new()); count]
        };
        let fetch = || {
            client.fetch_commits(
                server_index,
                CommitRange::new(1..=1),
                Duration::from_secs(5),
            )
        };

        service.lock().fetch_commits_response = empty_commits(ceiling);
        let (commits, _) = fetch().await.expect("a response at the ceiling is kept");
        assert_eq!(commits.len(), ceiling);

        service.lock().fetch_commits_response = empty_commits(ceiling + 1);
        assert!(matches!(
            fetch().await,
            Err(ConsensusError::TooManyCommitSyncEntries { peer, limit })
                if peer == server_index && limit == ceiling
        ));
    }

    /// Sent through the tonic server and client, a fast commit-sync message
    /// past the ceiling is refused while it is decoded and charged to the
    /// peer, whether it carries the commits or later transactions.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn a_fast_commit_sync_message_past_the_ceiling_is_refused_while_decoding() {
        use std::time::Duration;

        use super::{EntryLimit, FetchCommitsAndTransactionsResponse};
        use crate::network::NetworkClient as _;

        let service = Arc::new(Mutex::new(TestService::new()));
        let (_server, client, server_index, _) = serve(service.clone()).await;
        let ceiling = FetchCommitsAndTransactionsResponse::MAX_ENTRIES;
        let fetch = || {
            client.fetch_commits_and_transactions(
                server_index,
                CommitRange::new(1..=1),
                Duration::from_secs(5),
            )
        };

        // Empty commits, which the server sends as a single message. At the
        // ceiling the message decodes and the collector's own count check
        // rejects it.
        service.lock().fetch_commits_and_transactions_commits = vec![Bytes::new(); ceiling];
        assert!(matches!(
            fetch().await,
            Err(ConsensusError::TooManyCommitsFromPeer { .. })
        ));
        service.lock().fetch_commits_and_transactions_commits = vec![Bytes::new(); ceiling + 1];
        assert!(matches!(
            fetch().await,
            Err(ConsensusError::TooManyCommitSyncEntries { peer, limit })
                if peer == server_index && limit == ceiling
        ));

        // One commit with room for one transaction, then a message with one
        // transaction and one past the ceiling.
        {
            let mut service = service.lock();
            service.fetch_commits_and_transactions_commits =
                vec![Bytes::from(vec![0; SERIALIZED_TRANSACTION_REF_BYTES])];
            service.fetch_commits_and_transactions_chunks =
                vec![Ok(vec![Bytes::new()]), Ok(vec![Bytes::new(); ceiling + 1])];
        }
        let fetched = fetch().await.expect("the commits are accepted");
        let chunks: Vec<_> = fetched.transactions.collect().await;
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].as_ref().unwrap().len(), 1);
        assert!(matches!(
            &chunks[1],
            Err(ConsensusError::TooManyCommitSyncEntries { peer, limit })
                if *peer == server_index && *limit == ceiling
        ));
    }

    /// Starts a server at index 0 on `service`, and returns it with a client
    /// at index 1 and the store of misbehaviors the server records.
    async fn serve(
        service: Arc<Mutex<TestService>>,
    ) -> (
        TonicManager<Mutex<TestService>>,
        Arc<TonicClient>,
        AuthorityIndex,
        Arc<MisbehaviorStore>,
    ) {
        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let mut server = TonicManager::new(
            Arc::new(context.clone().with_authority_index(server_index)),
            keys[0].0.clone(),
        );
        let misbehavior_store = Arc::new(MisbehaviorStore::new(&context));
        server
            .install_service(service, misbehavior_store.clone())
            .await;
        let client = TonicManager::<Mutex<TestService>>::new(
            Arc::new(
                context
                    .clone()
                    .with_authority_index(context.committee.to_authority_index(1).unwrap()),
            ),
            keys[1].0.clone(),
        )
        .client();
        (server, client, server_index, misbehavior_store)
    }

    /// Opens a server-streaming call and returns its response stream without
    /// reading from it.
    async fn unread_call<Req, Res>(
        client: &TonicClient,
        peer: AuthorityIndex,
        path: &str,
        request: Req,
    ) -> Result<tonic::Response<tonic::Streaming<Res>>, tonic::Status>
    where
        Req: prost::Message + Default + Send + Sync + 'static,
        Res: prost::Message + Default + Send + Sync + 'static,
    {
        use std::time::Duration;

        use tonic::Request;

        let channel = client
            .channel_pool
            .get_channel(client.network_keypair.clone(), peer, Duration::from_secs(5))
            .await
            .unwrap();
        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready().await.unwrap();
        grpc.server_streaming(
            Request::new(request),
            http::uri::PathAndQuery::try_from(path).unwrap(),
            tonic_prost::ProstCodec::default(),
        )
        .await
    }

    /// Opens a call whose request message never arrives, so it stays open until
    /// the server answers or the caller drops it.
    async fn stalled_call<Req, Res>(
        client: &TonicClient,
        peer: AuthorityIndex,
        path: &str,
    ) -> Result<tonic::Response<tonic::Streaming<Res>>, tonic::Status>
    where
        Req: prost::Message + Default + Send + Sync + 'static,
        Res: prost::Message + Default + Send + Sync + 'static,
    {
        use std::time::Duration;

        use tonic::Request;

        let channel = client
            .channel_pool
            .get_channel(client.network_keypair.clone(), peer, Duration::from_secs(5))
            .await
            .unwrap();
        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready().await.unwrap();
        grpc.streaming(
            Request::new(stream::pending::<Req>()),
            http::uri::PathAndQuery::try_from(path).unwrap(),
            tonic_prost::ProstCodec::default(),
        )
        .await
    }

    /// The deprecated method decodes its request like any served method, so
    /// admission answers it before its body is read.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn the_deprecated_method_is_answered_without_reading_its_body() {
        use std::time::Duration;

        use parking_lot::Mutex;

        use super::{
            DEPRECATED_METHOD, DEPRECATED_METHOD_MESSAGE, GetLatestRoundsRequest,
            GetLatestRoundsResponse, TonicManager,
        };
        use crate::network::test_network::TestService;

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let server_context = Arc::new(context.clone().with_authority_index(server_index));
        let mut server = TonicManager::new(server_context, keys[0].0.clone());
        server
            .install_service(
                Arc::new(Mutex::new(TestService::new())),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let path = format!("{CONSENSUS_SERVICE_PATH_PREFIX}{DEPRECATED_METHOD}");
        let Err(status) = tokio::time::timeout(
            Duration::from_secs(5),
            stalled_call::<GetLatestRoundsRequest, GetLatestRoundsResponse>(
                &client,
                server_index,
                &path,
            ),
        )
        .await
        .expect("the server must answer without waiting for the request body") else {
            panic!("the deprecated method is not served");
        };
        assert_eq!(status.code(), tonic::Code::Unimplemented);
        assert_eq!(status.message(), DEPRECATED_METHOD_MESSAGE);
    }

    /// A refused connection fails the call at once, well before the caller's
    /// timeout.
    #[tokio::test]
    async fn refused_connection_fails_before_the_timeout() {
        use std::time::Duration;

        use parking_lot::Mutex;

        use super::TonicManager;
        use crate::network::test_network::TestService;

        let (context, keys) = Context::new_for_test(4);
        // Nothing listens at this peer's address, so every attempt is refused.
        let peer = context.committee.to_authority_index(0).unwrap();
        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.channel_pool.get_channel(
                client.network_keypair.clone(),
                peer,
                Duration::from_secs(30),
            ),
        )
        .await
        .expect("a refused connection must fail before the caller's timeout");
        assert!(matches!(
            result,
            Err(ConsensusError::NetworkClientConnection(_))
        ));
    }

    /// A caller retrying a refused connection leaves the connect lock free
    /// between attempts, so other callers to that peer still fail at once.
    #[tokio::test]
    async fn retrying_connect_does_not_hold_up_other_callers() {
        use std::time::Duration;

        use parking_lot::Mutex;

        use super::TonicManager;
        use crate::network::test_network::TestService;

        let (context, keys) = Context::new_for_test(4);
        // Nothing listens at this peer's address, so every attempt is refused.
        let peer = context.committee.to_authority_index(0).unwrap();
        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let retrying = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .channel_pool
                    .get_channel_with_retries(
                        client.network_keypair.clone(),
                        peer,
                        Duration::from_secs(30),
                    )
                    .await
            }
        });
        // Let the retrying caller make its first attempt.
        tokio::time::sleep(Duration::from_millis(200)).await;

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.channel_pool.get_channel(
                client.network_keypair.clone(),
                peer,
                Duration::from_secs(30),
            ),
        )
        .await
        .expect("the caller must not wait behind the retrying caller");
        assert!(matches!(
            result,
            Err(ConsensusError::NetworkClientConnection(_))
        ));

        retrying.abort();
    }

    /// A retrying caller connects to a peer that starts listening after its
    /// first attempt was refused.
    #[cfg(not(msim))]
    #[tokio::test]
    async fn retrying_connect_reaches_a_peer_that_starts_later() {
        use std::time::Duration;

        use parking_lot::Mutex;

        use super::TonicManager;
        use crate::network::test_network::TestService;

        let (context, keys) = Context::new_for_test(4);
        let server_index = context.committee.to_authority_index(0).unwrap();
        let client_context = Arc::new(
            context
                .clone()
                .with_authority_index(context.committee.to_authority_index(1).unwrap()),
        );
        let client =
            TonicManager::<Mutex<TestService>>::new(client_context, keys[1].0.clone()).client();

        let retrying = tokio::spawn({
            let client = client.clone();
            async move {
                client
                    .channel_pool
                    .get_channel_with_retries(
                        client.network_keypair.clone(),
                        server_index,
                        Duration::from_secs(10),
                    )
                    .await
            }
        });
        // Long enough for the first attempt to be refused.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut server = TonicManager::new(
            Arc::new(context.clone().with_authority_index(server_index)),
            keys[0].0.clone(),
        );
        server
            .install_service(
                Arc::new(Mutex::new(TestService::new())),
                Arc::new(MisbehaviorStore::new(&context)),
            )
            .await;

        tokio::time::timeout(Duration::from_secs(10), retrying)
            .await
            .expect("the retrying caller must connect before its timeout")
            .unwrap()
            .expect("the retrying caller must connect once the peer listens");
    }

    /// A commit above `max_commit_bytes` is kept while the response's commits
    /// stay within their total.
    #[tokio::test]
    async fn a_commit_above_max_commit_bytes_within_the_total_is_kept() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let commit_size = max_commit_bytes(
            context.committee.size(),
            context.protocol_config.gc_depth() as usize,
        ) + 1;
        let response = stream::iter([Ok(commit_chunk(commit_size))]);

        let response =
            collect_commits_and_transactions(&context, peer, &requested_range(), response)
                .await
                .expect("the commit is within the total");

        assert_eq!(response.commits.len(), 1);
    }

    /// The commits of a response may take `max_commit_bytes` for every commit
    /// the count cap admits, and the response is rejected past that.
    #[tokio::test]
    async fn commits_past_the_total_bytes_are_rejected() {
        let (context, _keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let max_commits_bytes = CommitSyncType::Fast.max_commits_per_response(&requested_range())
            * max_commit_bytes(
                context.committee.size(),
                context.protocol_config.gc_depth() as usize,
            );
        let flood = stream::iter([Ok(commit_chunk(max_commits_bytes)), Ok(commit_chunk(1))]);

        let result =
            collect_commits_and_transactions(&context, peer, &requested_range(), flood).await;

        assert!(matches!(
            result,
            Err(ConsensusError::TooManyCommitBytes { size, limit, .. })
                if size == max_commits_bytes + 1 && limit == max_commits_bytes
        ));
    }

    /// The TLS server name derived from an IPv6 address keeps its brackets and
    /// is invalid, so connecting to such a peer returns an error.
    #[tokio::test]
    async fn get_channel_to_an_ipv6_address_returns_an_error() {
        let (mut context, keys) = Context::new_for_test(4);
        let peer = AuthorityIndex::new_for_test(1);
        let mut authorities: Vec<_> = context
            .committee
            .authorities()
            .map(|(_, authority)| authority.clone())
            .collect();
        authorities[peer.value()].address = "/ip6/::1/udp/9000".parse().unwrap();
        context.committee = Committee::new(context.committee.epoch(), authorities);
        let channel_pool = ChannelPool::new(Arc::new(context));

        let result = channel_pool
            .get_channel(keys[0].0.clone(), peer, Duration::from_secs(1))
            .await;

        assert!(matches!(result, Err(ConsensusError::NetworkConfig(_))));
    }
}
