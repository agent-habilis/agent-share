//! A mesh peer, in a browser tab.
//!
//! This is the same engine the CLI runs — `agent-habilis-mesh` with its `host`
//! feature off — so a tab is a first-class member rather than a client of one.
//! It creates or joins a mesh, appears on every other member's roster, and
//! negotiates direct `WebRTC` data channels with them, CLI peers included.
//!
//! Two numbers come back out, and they describe different layers:
//!
//! - `peers_gossip` — the mesh roster: everyone we know is a member, however
//!   they are reached. Includes self, so a lone peer reads 1.
//! - `peers_direct` — live `WebRTC` sessions, i.e. peers we hold a direct data
//!   channel with. Always ≤ the roster, and the two converge once every peer
//!   has been negotiated with.
//!
//! Discovery needs no lookup service, which is what makes this work in a tab at
//! all: the mesh id carries a seed, the seed derives a rendezvous identity, and
//! every peer pre-registers that identity at a known relay rung. A browser has
//! no mDNS and no DHT; it does not need them.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

use agent_share_proto::PeerCard;
use agent_share_proto::card_retry::{CardRefusal, CardRetry};
use agent_share_proto::client::distinct_peers;
use agent_share_proto::framing::SECRET_LEN;
use agent_share_proto::mesh_key::share_mesh_key;
use agent_share_proto::roster::{MetaEntry, Roster, entries_from_meta};
use habilis_network::embed::{
    AppClass, EventLoopState, HandlerCtx, InboundApp, NodeApp, NodeDriver, SilentSink,
};
use habilis_network::net::{TransportHandles, TransportOpts};
use habilis_network::ops::{MergeCtx, StateMergeParams, broadcast_state_merge};
use habilis_network::protocol::Password;
use habilis_network::protocol::{
    AuthorKey, Authored, Channel, DirectorySelection, JoinTarget, LookupOpts, MeshConfig, MeshName,
    Nickname, TransportPolicy, UnlockError,
};
use habilis_network::runtime::{
    CreateParams, GoodbyeHandle, InjectedEndpoint, JoinParams, LiveCount, Node, Resolved,
    SendError, SetupError, SetupParams, SignalHandling, SliceError, derive_topic_mesh_with,
    setup_mesh,
};
use habilis_network_iroh_transport_util::ProtocolSet;
use wasm_bindgen::prelude::*;

/// Parts of a meta peer card known before the endpoint id exists.
///
/// Built by the TypeScript consumer (runtime, version, role, …). Wasm only
/// publishes what JS passes — it does not sniff `navigator.userAgent`.
#[derive(Debug, Clone)]
pub(crate) struct CardParts {
    pub version: String,
    pub runtime: String,
    pub transport: String,
    pub role: Option<String>,
    /// See `PeerCard::mount`. Set by the connect path, never by JS.
    pub mount: Option<String>,
}

impl CardParts {
    fn into_card(self, endpoint: String) -> PeerCard {
        PeerCard::new(
            endpoint,
            self.version,
            self.runtime,
            self.transport,
            self.role,
        )
        .with_mount(self.mount)
    }
}

/// The manifest fingerprint on our own card, shared with [`MeshPeer`].
///
/// A cell rather than a field on [`CardParts`] because the browser cannot know
/// it at join: `join_share` runs from the client constructor, before any
/// manifest has been fetched. Without this the card would advertise no tree for
/// the tab's whole life. The native peer carries the same split.
pub(crate) type SharedTree = Arc<Mutex<Option<String>>>;

/// What this tab advertises it can give.
///
/// The two travel together because they are published together and read
/// together: `serving` is the whole-slot contract a reader picks an `OP_READ`
/// source with, and `holding` says whether it is worth asking for chunks at all
/// — see `PeerCard::holding`. A tab part-way through a download is `holding`
/// with nothing servable whole, which is the state the pair exists to express.
/// The native peer carries the same split.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Advertised {
    /// Slots servable whole, as `agent_share_proto::serving` encodes them.
    pub(crate) serving: Option<String>,
    /// Whether this tab holds any chunk of the share.
    pub(crate) holding: bool,
}

/// Shared for the same reason as [`SharedTree`].
pub(crate) type SharedServing = Arc<Mutex<Advertised>>;

/// What the outside world can ask the share driver to do. See the native
/// `ShareRequest`; the two are deliberately the same shape.
pub(crate) enum ShareRequest {
    /// Re-publish our meta card, picking up whatever [`SharedTree`] now holds.
    RepublishCard,
}

/// Fallback when JS omits a card (lab / older callers). No UA sniffing.
pub(crate) fn default_card_parts(
    default_transport: &str,
    default_role: Option<String>,
) -> CardParts {
    CardParts {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        runtime: "browser".to_owned(),
        transport: default_transport.to_owned(),
        role: default_role,
        mount: None,
    }
}

/// Parse `{ version, runtime, transport?, role? }` from JS.
pub(crate) fn parse_card_parts(
    value: &JsValue,
    default_transport: &str,
    default_role: Option<String>,
) -> Result<CardParts, JsValue> {
    let version = js_sys::Reflect::get(value, &JsValue::from_str("version"))
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| JsValue::from_str("peer card.version must be a non-empty string"))?;
    let runtime = js_sys::Reflect::get(value, &JsValue::from_str("runtime"))
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| JsValue::from_str("peer card.runtime must be a non-empty string"))?;
    let transport = js_sys::Reflect::get(value, &JsValue::from_str("transport"))
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_transport.to_owned());
    let role = js_sys::Reflect::get(value, &JsValue::from_str("role"))
        .ok()
        .and_then(|v| v.as_string())
        .filter(|s| !s.is_empty())
        .or(default_role);
    Ok(CardParts {
        version,
        runtime,
        transport,
        role,
        mount: None,
    })
}

use habilis_network::net::MAX_CONNECTIONS;

/// Bind the endpoint a tab shares with its share's mesh, on `handle`.
///
/// The engine binds it: since habilis-network#24 an [`InjectedEndpoint`] has
/// one constructor, which installs the transports and the admission hook the
/// mesh enforces its direct-peer cap on. The caller reads the endpoint back
/// with [`InjectedEndpoint::endpoint`] to speak the mount protocol on it. The
/// handle is the caller's so it can keep the hub its signal handler answers on.
///
/// # Errors
/// The handle was made for another key, or the endpoint does not bind.
pub(crate) async fn bind_shared(
    lookups: &agent_share_proto::lookup::LookupOpts,
    key: habilis_network::iroh::SecretKey,
    handle: habilis_network_iroh_webrtc_transport::WebRtcHandle,
    alpns: Vec<Vec<u8>>,
) -> Result<InjectedEndpoint, JsValue> {
    let mut handles = TransportHandles::default();
    handles.webrtc = Some(handle);
    InjectedEndpoint::bind(&mesh_lookups(lookups), key, alpns, handles, MAX_CONNECTIONS)
        .await
        .map_err(|error| err("bind the share endpoint", &error))
}

/// A share's lookups, as the engine spells them.
///
/// Structurally identical types in two crates, converted by hand in both leaf
/// crates that see both. `agent-share-proto` stays wasm-clean and
/// `iroh-base`-only, so it must not depend on the engine just to spare these
/// ten lines; the CLI carries the same ones.
fn mesh_lookups(
    share: &agent_share_proto::lookup::LookupOpts,
) -> habilis_network::protocol::LookupOpts {
    use agent_share_proto::lookup::RelayChoice as ShareRelay;
    use habilis_network::protocol::RelayChoice as MeshRelay;
    habilis_network::protocol::LookupOpts::new(match &share.relay {
        ShareRelay::Disabled => MeshRelay::Disabled,
        ShareRelay::Pinned => MeshRelay::Pinned,
        ShareRelay::Custom(urls) => MeshRelay::Custom(urls.clone()),
    })
    .mdns(share.mdns)
    .dht(share.dht)
}

/// Peer cards from meta `/peers/<key>/card`, beside the roster saying which
/// of their authors are still here.
///
/// Shared with [`MeshPeer`] rather than owned by the driver: the driver runs
/// inside the engine's event loop and cannot be reached from the outside, so
/// the loop writes here and the page reads. The CLI peer carries the same
/// split for the same reason.
type ClientBook = Arc<Mutex<Roster>>;

/// The author keys (lowercase hex) the engine currently counts as present,
/// ours included.
///
/// `roster_snapshot()` reports active peers *and* the quiet ones it evicted
/// for silence; only the active half is present, which is exactly the set
/// behind the peer count (`tick_sweep` drops a quiet peer from `peers` and
/// rewrites that count in the same breath).
///
/// Our own key is added because we are never on our own roster and are
/// unquestionably here. Leaving it out would hide our own card.
fn present_keys(state: &EventLoopState, own: &AuthorKey) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = state
        .roster_snapshot()
        .peers
        .into_iter()
        .filter(|entry| !entry.quiet)
        .map(|entry| entry.key.to_string())
        .collect();
    keys.insert(own.to_string());
    keys
}

/// Share-mesh driver: presence plus mesh/app metadata on the meta card.
struct ShareMeshDriver {
    parts: CardParts,
    tree: SharedTree,
    serving: SharedServing,
    book: ClientBook,
    /// When to write the card again after the engine refused a write.
    retry: CardRetry<n0_future::time::Instant>,
    /// Asks the node for a republish. Set once the node runs; a closure, so
    /// that the driver needs no name for the channel type.
    republish: Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>,
}

impl ShareMeshDriver {
    fn new(
        parts: CardParts,
        tree: SharedTree,
        serving: SharedServing,
        book: ClientBook,
        republish: Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>,
    ) -> Self {
        Self {
            parts,
            tree,
            serving,
            book,
            retry: CardRetry::default(),
            republish,
        }
    }

    /// Publish mesh/app identity onto `/peers/<key>/card` (meta channel).
    async fn publish_card(&mut self, state: &mut EventLoopState, ctx: &HandlerCtx<'_>) {
        let card = self
            .parts
            .clone()
            .into_card(ctx.endpoint.id().to_string())
            .with_tree(self.tree.lock().ok().and_then(|tree| tree.clone()))
            .with_serving(
                self.serving
                    .lock()
                    .ok()
                    .and_then(|advertised| advertised.serving.clone()),
            )
            .with_holding(
                self.serving
                    .lock()
                    .ok()
                    .map(|advertised| advertised.holding),
            );
        let merge = serde_json::json!({ "card": card.to_card_value() });
        if let Err(error) = broadcast_state_merge(
            state,
            StateMergeParams::new(MergeCtx::from(ctx), Channel::Meta, merge).surface(false),
        )
        .await
        {
            // Swallowed before — silent failure left other tabs unable to name this peer.
            web_sys::console::warn_1(&JsValue::from_str(&format!(
                "share meta peer card publish failed: {error}"
            )));
            if matches!(error, SendError::State(SliceError::RateLimited)) {
                self.retry.refused(n0_future::time::Instant::now());
            } else if matches!(error, SendError::State(SliceError::TooManyAuthors { .. })) {
                let _ = self.retry.unrecoverable(CardRefusal::TooManyAuthors);
            } else if matches!(error, SendError::State(SliceError::GoneKey)) {
                let _ = self.retry.unrecoverable(CardRefusal::GoneKey);
            }
        } else {
            self.retry.accepted();
        }
        self.refresh_book(state, ctx);
    }

    /// Rebuild the shared roster from the live meta document and the engine's
    /// own list of who is present.
    ///
    /// A full rebuild per event rather than a patch. The document is the
    /// authority and it is small — one card per peer — so re-reading it costs
    /// nothing next to the gossip round-trip that triggered it, and it cannot
    /// drift from what the CRDT actually says.
    ///
    /// Both halves are re-read together on purpose. They change on different
    /// events — a card arrives on the meta channel, a departure is an absence,
    /// an eviction is a timer — so reading one without the other is how the
    /// two drift into disagreeing about the same peer.
    fn refresh_book(&self, state: &EventLoopState, ctx: &HandlerCtx<'_>) {
        let next = Roster::new(
            entries_from_meta(&state.view(Channel::Meta)),
            present_keys(state, &ctx.our_pubkey),
        );
        if let Ok(mut book) = self.book.lock() {
            *book = next;
        }
    }
}

#[habilis_network::async_trait]
impl NodeApp for ShareMeshDriver {
    fn classify(&self, _message: &Authored) -> AppClass {
        AppClass::BEAT | AppClass::VALID
    }

    async fn on_app_frame(
        &mut self,
        _frame: InboundApp<'_>,
        _state: &mut EventLoopState,
        _ctx: &HandlerCtx<'_>,
    ) -> bool {
        false
    }

    fn on_meta_applied(
        &mut self,
        _author: &AuthorKey,
        state: &mut EventLoopState,
        ctx: &HandlerCtx<'_>,
    ) {
        self.refresh_book(state, ctx);
    }

    async fn on_meshed(&mut self, state: &mut EventLoopState, ctx: &HandlerCtx<'_>) {
        self.publish_card(state, ctx).await;
    }

    async fn on_peer_left(
        &mut self,
        _key: &AuthorKey,
        _nickname: &Nickname,
        state: &mut EventLoopState,
        ctx: &HandlerCtx<'_>,
    ) {
        self.refresh_book(state, ctx);
    }
}

#[habilis_network::async_trait]
impl NodeDriver for ShareMeshDriver {
    type Session = ShareRequest;
    type Http = ();
    type Ipc = serde_json::Value;

    async fn handle_session(
        &mut self,
        req: ShareRequest,
        state: &mut EventLoopState,
        ctx: &HandlerCtx<'_>,
    ) -> bool {
        match req {
            ShareRequest::RepublishCard => {
                self.publish_card(state, ctx).await;
                true
            }
        }
    }

    async fn on_startup(&mut self, state: &mut EventLoopState, ctx: &HandlerCtx<'_>) {
        self.publish_card(state, ctx).await;
    }

    fn earliest_deadline(&self) -> Option<n0_future::time::Instant> {
        self.retry.deadline()
    }

    /// The engine refused the last write of the card for its rate limit: ask
    /// the node to write it again. This hook has no engine state to write with.
    fn expire_deadlines(&mut self, now: n0_future::time::Instant) {
        if self.retry.due(now)
            && let Some(republish) = self.republish.get()
        {
            republish();
        }
    }

    /// The only signal a silence eviction gives an app.
    ///
    /// A peer evicted for going quiet produces no meta event and no
    /// `on_peer_left` — that hook fires for a graceful departure only, because
    /// a quiet peer may still return. It is also the only thing that notices a
    /// tab that was closed, since a page teardown runs no broadcast. Without
    /// this tick the shared roster would keep listing peers the engine had
    /// already stopped counting, which is most of how the Peers list and the
    /// mesh count came to disagree.
    async fn on_tick(&mut self, state: &mut EventLoopState, ctx: &HandlerCtx<'_>) {
        self.refresh_book(state, ctx);
    }
}

/// A live mesh membership held by this tab.
#[wasm_bindgen]
pub struct MeshPeer {
    mesh_id: String,
    nickname: String,
    /// Roster size, mirrored out of the event loop on every membership change
    /// and on its periodic refresh. Lock-free, so the UI can poll it per frame
    /// without a request/response hop into the loop.
    live: LiveCount,
    hub: Arc<habilis_network_iroh_webrtc_transport::BrowserHubTransport>,
    /// Peer cards from meta `/peers/<key>/card`, keyed by endpoint id.
    clients: ClientBook,
    /// The manifest fingerprint on our card. See [`SharedTree`].
    tree: SharedTree,
    /// Which slots this tab advertises. See [`SharedServing`].
    serving: SharedServing,
    /// Behind a `RefCell` so [`MeshPeer::leave`] can take `&self` — see the
    /// note there on why a `self`-by-value method is a trap through
    /// wasm-bindgen.
    node: RefCell<Option<Node<ShareMeshDriver>>>,
    /// Kept beside the node because `leave` takes the node out and then waits,
    /// and a page that unloads in that wait must still say goodbye.
    goodbye: GoodbyeHandle,
}

#[wasm_bindgen]
impl MeshPeer {
    /// Mint a new mesh and join it. The returned peer's `mesh_id` is what other
    /// peers — browser or CLI — pass to [`MeshPeer::join`].
    ///
    /// # Errors
    /// Endpoint bind failure, or no reachable relay.
    pub async fn create(
        transport: Option<String>,
        card: Option<JsValue>,
    ) -> Result<MeshPeer, JsValue> {
        console_error_panic_hook::set_once();
        let transports = parse_transport(transport.as_deref())?;
        let resolved = CreateParams::new(
            MeshName::random(),
            None,
            // The relay ladder is the load-bearing leg: it is the only one a tab
            // has, and the rendezvous homes on it. mDNS and DHT are simply
            // absent off a host, so asking for them costs nothing and buys
            // nothing here — but a CLI peer on the same mesh does use them.
            MeshConfig::new(
                LookupOpts::public_preset(),
                None,
                None,
                TransportPolicy::default(),
            ),
            DirectorySelection::Unset,
        )
        .resolve()
        .map_err(|error| err("resolve create params", &error))?;
        let parts = match card.as_ref() {
            Some(value) => parse_card_parts(value, "webrtc", None)?,
            None => default_card_parts("webrtc", None),
        };
        spawn_peer(resolved, transports, None, parts).await
    }

    /// Join an existing mesh by its id.
    ///
    /// # Errors
    /// Unparseable id, endpoint bind failure, or no reachable relay.
    pub async fn join(
        mesh_id: String,
        transport: Option<String>,
        card: Option<JsValue>,
    ) -> Result<MeshPeer, JsValue> {
        console_error_panic_hook::set_once();
        let transports = parse_transport(transport.as_deref())?;
        let target = mesh_id
            .trim()
            .parse::<JoinTarget>()
            .map_err(|error| err("parse mesh id", &error))?;
        let resolved = JoinParams::new(target, None, None)
            .resolve()
            .map_err(|error| err("resolve join params", &error))?;
        let parts = match card.as_ref() {
            Some(value) => parse_card_parts(value, "webrtc", None)?,
            None => default_card_parts("webrtc", None),
        };
        spawn_peer(resolved, transports, None, parts).await
    }

    /// Join the mesh a *share* belongs to, derived from its ticket secret.
    ///
    /// Not exposed to JS: a caller holding the ticket already gets this for
    /// free from `ShareClient`/`ShareProducer`, and handing out a
    /// secret-taking constructor would invite passing the bearer token around
    /// by hand.
    ///
    /// Hashes before deriving for the same reason the CLI does — the engine
    /// carries the topic string into user-facing surfaces, so it must not be
    /// the secret. Both ends call `share_mesh_key`, which is why they agree.
    /// Join a share's mesh on an endpoint the caller already owns, registering
    /// the caller's ALPNs on the Router that comes with it.
    ///
    /// The producer's path. Unlike a viewer, a producer *serves* protocols, and
    /// iroh permits one accept loop per endpoint — so its ALPNs must ride the
    /// mesh's Router rather than a loop of its own.
    pub(crate) async fn join_share_with(
        resolved: Resolved,
        shared: InjectedEndpoint,
        protocols: ProtocolSet,
        card: CardParts,
    ) -> Result<MeshPeer, JsValue> {
        spawn_peer_inner(
            resolved,
            TransportOpts::default(),
            Some(shared),
            protocols,
            card,
        )
        .await
    }

    /// As [`Self::join_share_with`], but for a peer that may not own the
    /// endpoint: `shared` is the mount's endpoint when there is one (the
    /// WebRTC path), else the mesh builds its own. `protocols` ride the mesh's
    /// Router either way — this is how a *viewer* serves the share's ALPNs
    /// too, which is what makes a seeding tab actually answer reads instead
    /// of only advertising them.
    pub(crate) async fn join_share(
        resolved: Resolved,
        shared: Option<InjectedEndpoint>,
        protocols: ProtocolSet,
        card: CardParts,
    ) -> Result<MeshPeer, JsValue> {
        spawn_peer_inner(resolved, TransportOpts::default(), shared, protocols, card).await
    }

    #[wasm_bindgen(getter)]
    pub fn mesh_id(&self) -> String {
        self.mesh_id.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn nickname(&self) -> String {
        self.nickname.clone()
    }

    /// The WebRTC hub this peer negotiates mesh sessions on.
    pub(crate) fn hub(&self) -> &Arc<habilis_network_iroh_webrtc_transport::BrowserHubTransport> {
        &self.hub
    }

    /// Publish the manifest fingerprint this tab is on.
    ///
    /// The browser cannot supply this at join — `join_share` runs from the
    /// client constructor, before any manifest exists — so without calling this
    /// the tab advertises no tree for its whole life and is never a candidate
    /// source for anyone.
    ///
    /// Idempotent by value, and that is the debounce: a card rewrite is a CRDT
    /// merge broadcast to the whole mesh, and callers fire far more often than
    /// the value changes. The native peer's `set_tree` is the same function.
    pub(crate) async fn set_tree(&self, fingerprint: String) {
        {
            // Scoped: never hold a std `Mutex` across the await below.
            let Ok(mut current) = self.tree.lock() else {
                return;
            };
            if current.as_deref() == Some(fingerprint.as_str()) {
                return;
            }
            *current = Some(fingerprint);
        }
        // Cloned out rather than borrowed across the await: `node` lives behind
        // a `RefCell`, and holding that borrow over a yield point is how a
        // browser task panics on a re-entrant borrow.
        let sender = self.node.borrow().as_ref().map(Node::sender);
        let Some(sender) = sender else {
            return;
        };
        if let Err(error) = sender.send(ShareRequest::RepublishCard).await {
            web_sys::console::debug_1(&JsValue::from_str(&format!(
                "[share] republishing the card failed: {error}"
            )));
        }
    }

    /// Publish which manifest slots this tab can serve.
    ///
    /// The same debounce-by-value as [`Self::set_tree`], and for the same
    /// reason: this rides a CRDT merge broadcast to the whole mesh, and a sync
    /// that fetched nothing new must not cost everyone a gossip round.
    ///
    /// `None` clears the field, which reads as *cannot vouch* rather than
    /// *holds nothing* — the distinction `serving` is built on.
    pub(crate) async fn set_serving(&self, encoded: Option<String>, holding: bool) {
        {
            let next = Advertised {
                serving: encoded,
                holding,
            };
            // Scoped: never hold a std `Mutex` across the await below.
            let Ok(mut current) = self.serving.lock() else {
                return;
            };
            if *current == next {
                return;
            }
            *current = next;
        }
        let sender = self.node.borrow().as_ref().map(Node::sender);
        let Some(sender) = sender else {
            return;
        };
        if let Err(error) = sender.send(ShareRequest::RepublishCard).await {
            web_sys::console::debug_1(&JsValue::from_str(&format!(
                "[share] republishing the card failed: {error}"
            )));
        }
    }

    /// Meta peer cards of the peers the engine says are here.
    ///
    /// Departed peers are dropped, because nothing removes their CRDT entry
    /// and a tab that is closed cannot remove its own — the page is torn down
    /// before any broadcast runs. So the document only grows, and reading it
    /// unfiltered is what listed peers that had long gone.
    pub(crate) fn known_cards(&self) -> Vec<PeerCard> {
        self.clients
            .lock()
            .ok()
            .map(|book| book.present())
            .unwrap_or_default()
    }

    /// Every meta peer card the document holds, present or not.
    ///
    /// For decorating a row that exists for its own reasons — ours, the
    /// producer's, a live data channel's. Those rows do not come from the
    /// roster, so filtering their cards by it would turn a peer we are
    /// talking to right now into an unnamed one.
    pub(crate) fn all_cards(&self) -> Vec<PeerCard> {
        self.clients
            .lock()
            .ok()
            .map(|book| book.all())
            .unwrap_or_default()
    }

    /// Members on the gossip roster, including self — so a lone peer reads 1.
    #[wasm_bindgen(getter)]
    pub fn peers_gossip(&self) -> u32 {
        u32::try_from(self.live.load(Ordering::Relaxed)).unwrap_or(u32::MAX)
    }

    /// Peers we hold a live `WebRTC` data channel with. Excludes self.
    #[wasm_bindgen(getter)]
    pub fn peers_direct(&self) -> u32 {
        let sessions = self.hub.live_peer_ids().map(|id| id.to_string());
        u32::try_from(distinct_peers(sessions, &self.all_cards()).len()).unwrap_or(u32::MAX)
    }

    /// The direct-session ceiling this peer negotiates up to.
    #[wasm_bindgen(getter)]
    pub fn max_direct(&self) -> u32 {
        u32::try_from(MAX_CONNECTIONS).unwrap_or(u32::MAX)
    }

    /// Leave the mesh: broadcast `Left` so peers drop us now rather than on a
    /// silence timeout, then wind the loop down. Idempotent.
    ///
    /// `&self`, not `self`: a `self`-by-value method compiles to a
    /// `__destroy_into_raw()` in the wasm-bindgen glue, so a second call from
    /// JS passes a null pointer and traps the whole wasm instance. The lab
    /// page calls this directly.
    ///
    /// # Errors
    /// The event loop returned an error while shutting down.
    pub async fn leave(&self) -> Result<(), JsValue> {
        // Scoped: the `RefMut` must not be alive across the await below.
        let node = self.node.borrow_mut().take();
        if let Some(node) = node {
            node.leave()
                .await
                .map_err(|error| err("leave mesh", &error))?;
        }
        Ok(())
    }

    /// Leave at once, in the stack of a `pagehide` handler. The loop signs a
    /// new `Left`, sends it first and ends with no wait: a timer does not fire
    /// after `pagehide`, so nothing here waits on one. A later `leave` or
    /// `goodbye` finds no node and does nothing.
    pub(crate) fn goodbye(&self) {
        let _ = self.goodbye.now();
        if let Some(node) = self.node.borrow_mut().take() {
            wasm_bindgen_futures::spawn_local(async move {
                let _ = node.leave().await;
            });
        }
    }
}

/// Stand the node up from resolved params. Shared by create and join — the only
/// difference between them is the `SetupKind` that lands here.
/// Everything needed to name a share's mesh, and to unlock it.
///
/// Bundled because the four travel together through every join, and because two
/// adjacent `Option<&str>` arguments — the mesh id and the password — are
/// exactly the shape that gets swapped in silence.
pub(crate) struct ShareMeshRef<'a> {
    /// The id the ticket carried, or `None` when it carried none.
    pub(crate) mesh_id: Option<&'a str>,
    /// The ticket secret, to derive the id when the ticket has none.
    pub(crate) secret: &'a [u8; SECRET_LEN],
    /// The share's own reach, read off the ticket both ends share.
    pub(crate) lookups: &'a agent_share_proto::lookup::LookupOpts,
    /// The password, on a protected share.
    pub(crate) password: Option<&'a str>,
}

/// The mesh a share belongs to, resolved for joining — and where a wrong
/// password is caught.
///
/// The browser twin of the CLI's `mount::mesh`. `mesh_id` is what the ticket
/// carried: on a protected share it holds the password verifier `habilis-network` baked
/// in, so `JoinParams::resolve` can stretch the password and compare it here,
/// locally, with no producer and no network. That matters because a share is
/// designed to outlive its producer — a check that needs one usually cannot run.
///
/// `None` means the ticket predates the field, so the id is derived the way a
/// producer would. That still joins the right mesh, but leaves nothing to check
/// against, and a wrong password falls back to the producer's refusal.
pub(crate) fn resolve_share(share: ShareMeshRef<'_>) -> Result<Resolved, JsValue> {
    let ShareMeshRef {
        mesh_id,
        secret,
        lookups,
        password,
    } = share;
    let mesh_id = match mesh_id {
        Some(mesh_id) => mesh_id.to_owned(),
        None => mint_share_mesh_id(secret, lookups, password)?,
    };
    let target = mesh_id
        .parse::<JoinTarget>()
        .map_err(|error| err("parse the share mesh id", &error))?;
    JoinParams::new(
        target,
        None,
        password.map(|password| Password::new(password.to_owned())),
    )
    .resolve()
    .map_err(explain_password_error)
}

/// Derive this share's mesh id, baking in the password verifier when there is
/// a password.
///
/// Hashes before deriving: the engine carries the topic string into its state
/// file and user-facing lines, so it must not be the bearer secret. Derived
/// from the *secret*, with the password layered on by `habilis-network` — which switches
/// every derivation onto the stretched key, so the mesh stays unreachable
/// without the password.
pub(crate) fn mint_share_mesh_id(
    secret: &[u8; SECRET_LEN],
    lookups: &agent_share_proto::lookup::LookupOpts,
    password: Option<&str>,
) -> Result<String, JsValue> {
    // The share's own reach, from the ticket both ends read — not the public
    // preset. See `derive_topic_mesh_with`.
    let mut mesh = derive_topic_mesh_with(&share_mesh_key(secret), mesh_lookups(lookups))
        .map_err(|error| err("derive the share mesh", &error))?;
    if let Some(password) = password {
        mesh.set_password(Password::new(password.to_owned()));
    }
    Ok(mesh.to_string())
}

/// Rewrite `habilis-network`'s password errors so the page can act on them.
///
/// Matched on [`SetupError`], which names each way a password is refused. The
/// `unauthorized:` prefix is what puts the password form back up.
fn explain_password_error(error: SetupError) -> JsValue {
    // `if` rather than `match`: `SetupError` is `#[non_exhaustive]`, so a match
    // needs a catch-all arm, and the workspace denies those on enums.
    if matches!(
        error,
        SetupError::PasswordRequired
            | SetupError::Unlock(
                UnlockError::PasswordRequired
                    | UnlockError::NoPassword
                    | UnlockError::WrongPassword
            )
    ) {
        return crate::unauthorized(&error.to_string());
    }
    err("resolve the share mesh join", &error)
}

/// `None` / `"dynamic"` ⇒ everything available; `"webrtc"` ⇒ WebRTC-only data
/// plane. A tab has no IP transports either way, so this mostly matters for
/// symmetry with the CLI flag — and so a browser-side test can *state* the
/// contract it is asserting rather than relying on the target implying it.
fn parse_transport(mode: Option<&str>) -> Result<TransportOpts, JsValue> {
    match mode.map(str::trim).filter(|mode| !mode.is_empty()) {
        None | Some("dynamic") => Ok(TransportOpts::default()),
        Some("webrtc") => Ok(TransportOpts::webrtc_only()),
        Some(other) => Err(JsValue::from_str(&format!(
            "unknown transport {other:?}; expected `webrtc` or `dynamic`"
        ))),
    }
}

async fn spawn_peer(
    resolved: Resolved,
    transports: TransportOpts,
    shared: Option<InjectedEndpoint>,
    card: CardParts,
) -> Result<MeshPeer, JsValue> {
    spawn_peer_inner(resolved, transports, shared, ProtocolSet::default(), card).await
}

async fn spawn_peer_inner(
    resolved: Resolved,
    transports: TransportOpts,
    injected: Option<InjectedEndpoint>,
    protocols: ProtocolSet,
    card: CardParts,
) -> Result<MeshPeer, JsValue> {
    let Resolved { kind, author, .. } = resolved;
    let live = LiveCount::default();
    let clients: ClientBook = Arc::new(Mutex::new(Roster::default()));
    // A tab writes no files and binds no socket. Both are already optional on
    // the engine, so this is configuration rather than a special case.
    let mut params = SetupParams::new(author.clone(), SilentSink::default())
        .with_protocols(protocols)
        .transports(transports)
        .live_count(live.clone());
    // Join on the caller's endpoint when there is one, so the caller's signal
    // handler and the mesh answer on the same hub.
    if let Some(injected) = injected {
        params = params.endpoint(injected);
    }
    let config = setup_mesh(kind, params)
        .await
        .map_err(|error| err("set up mesh", &error))?;

    let mesh_id = config.mesh_id().as_str().to_owned();
    let hub = config.webrtc_handle().transport();
    // Seed our own card so Info does not wait on meta sync to self, and mark
    // it present, because we are never on our own roster and would otherwise
    // be filtered out of our own list. Under a local placeholder rather than
    // our author key: the key is the engine's session key, which exists only
    // once the loop runs, and the loop's first refresh replaces this book
    // wholesale with entries keyed the real way.
    let own = MetaEntry {
        key: "self".to_owned(),
        card: card.clone().into_card(hub.local_id().to_string()),
    };
    if let Ok(mut book) = clients.lock() {
        let mut present = BTreeSet::new();
        present.insert(own.key.clone());
        *book = Roster::new(vec![own], present);
    }
    // `SignalHandling::Leave` — there are no process signals in a tab, and the
    // engine's signal registration is host-only anyway.
    let tree: SharedTree = Arc::new(Mutex::new(None));
    let serving: SharedServing = Arc::new(Mutex::new(Advertised::default()));
    let republish = Arc::new(OnceLock::new());
    let driver = ShareMeshDriver::new(
        card,
        Arc::clone(&tree),
        Arc::clone(&serving),
        Arc::clone(&clients),
        Arc::clone(&republish),
    );
    let node = Node::spawn(config, driver, None, SignalHandling::Leave);
    let sender = node.sender();
    let _ = republish.set(Box::new(move || {
        let _ = sender.try_send(ShareRequest::RepublishCard);
    }));
    Ok(MeshPeer {
        mesh_id,
        nickname: author.to_string(),
        live,
        hub,
        clients,
        tree,
        serving,
        goodbye: node.goodbye_handle(),
        node: RefCell::new(Some(node)),
    })
}

fn err(context: &str, error: &impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&format!("{context}: {error}"))
}
