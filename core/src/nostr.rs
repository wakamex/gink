//! A Nostr account: private messages with one person and in groups, as NIP-17 has them, which other
//! Nostr programs such as 0xchat show too. The account is its secret key, and signing in is giving
//! that key, "nsec1..." or 64 hex digits. (Relays given after the key, with spaces between, are asked
//! in place of LOOKUP and INBOX, for a relay of one's own.)
//!
//! A message travels as an event nobody signs (the rumor), sealed by its sender and wrapped for each
//! receiver apart under a key used once, so a relay sees only whom a wrap is for. It is put on the
//! relays its receiver publishes for that (a kind 10050 list), and one copy goes to the sender's own,
//! which is how the account's other programs show what was sent here. A group is nothing but the set
//! of people a message is for: with one person more or fewer it is another group.
//!
//! What a relay holds is asked for at each connection, from LOOKBACK before it last gave everything,
//! since a wrap's time is up to two days earlier than its sending. Nothing is published but messages:
//! the account's profile and relay lists are left as its other programs have them.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use nostr::nips::nip59::{GiftWrapBuilder, UnwrappedGift};
use nostr::prelude::{Event as Signed, EventBuilder, EventId, Filter, FinalizeEvent, FinalizeUnsignedEvent, Keys, Kind, PublicKey, RelayMessage, RelayUrl, SubscriptionId, Tag, Timestamp, ToBech32, UnsignedEvent};
use nostr_sdk::prelude::{Client, ClientBuilder, ClientNotification, Relay, RelayNotification, RelayStatus, SignerAuthenticator};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;

use crate::db::{NewMessage, Waiting};
use crate::shared::{now_ms, Command, Event, Shared, State};

const DIRECT: i64 = 0;
const GROUP: i64 = 1;
/// Relays that hold many people's names and relay lists.
const LOOKUP: &[&str] = &["wss://purplepag.es", "wss://relay.damus.io", "wss://nos.lol", "wss://relay.primal.net"];
/// Where messages are looked for when the account has published no list of its own: relays that
/// carried every message tools/relay-check wrote, on 2026-12-21 or 2026-12-26. One or another is often down.
const INBOX: &[&str] = &["wss://relay.primal.net", "wss://relay.ditto.pub", "wss://nostr.data.haus", "wss://nos.lol", "wss://offchain.pub"];
/// Relays that say they took a private message and do not have it afterwards, all or some of them, by
/// the checks of both days. A copy goes there too, but does not count as sent.
const LOSES: &[&str] = &["wss://relay.damus.io", "wss://relay.snort.social"];
/// How many relays of a person's list are used: NIP-17 asks people for one to three.
const MAX_RELAYS: usize = 5;
/// How long a relay has to answer.
const ANSWER: Duration = Duration::from_secs(10);
/// How long the first relay has to give what it holds before what came so far is shown.
const GATHER: Duration = Duration::from_secs(20);
/// How much longer the others are waited for once one relay has answered a question asked of several.
const REST: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(30);
/// How often names and relay lists are looked up again.
const STALE: Duration = Duration::from_secs(3600);
/// A wrap is dated up to two days before it was sent; an hour more is for clocks that differ.
const LOOKBACK_S: u64 = 49 * 3600;
/// How many events are asked for at once, which is as many as most relays give.
const PAGE: usize = if cfg!(test) { 50 } else { 500 };
/// How many of a message's copies are on their way at once: relays refuse bursts.
const COPIES: usize = 3;
/// After this many failures a message waits until the user sends it again.
const TRIES: i64 = 8;
const NAME_MAX: usize = 64;
const TITLE_MAX: usize = 60;
const LIVE: &str = "gink-inbox";

/// What the account's key and relays are, from what was typed.
#[derive(Clone)]
struct SignIn {
    keys: Keys,
    lookup: Vec<RelayUrl>,
    inbox: Vec<RelayUrl>,
}

fn parse_sign_in(typed: &str) -> Result<SignIn, String> {
    let mut words = typed.split_whitespace();
    // (what is wrong with it is not told by the library's own words, which could repeat the key)
    let keys = words.next().and_then(|key| Keys::parse(key).ok()).ok_or("that is not a Nostr secret key, which starts with nsec1")?;
    let own = words.map(|url| RelayUrl::parse(url).map_err(|_| format!("{url} is not a relay's address"))).collect::<Result<Vec<_>, _>>()?;
    let usual = |urls: &[&str]| urls.iter().filter_map(|url| RelayUrl::parse(url).ok()).collect::<Vec<_>>();
    Ok(if own.is_empty() { SignIn { keys, lookup: usual(LOOKUP), inbox: usual(INBOX) } } else { SignIn { keys, lookup: own.clone(), inbox: own } })
}

/// The public key of the secret key typed to sign in, or what is wrong with it.
pub fn public_key(typed: &str) -> Result<String, String> {
    parse_sign_in(typed).map(|s| s.keys.public_key().to_hex())
}

/// Starts the account's thread and returns the channel its commands go to.
pub fn spawn(shared: Arc<Shared>, account: i64, secret: String) -> mpsc::UnboundedSender<Command> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name(format!("nostr-{account}"))
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
            tokio::task::LocalSet::new().block_on(&runtime, run(shared, account, secret, rx));
        })
        .expect("a thread");
    tx
}

async fn run(shared: Arc<Shared>, account: i64, secret: String, mut commands: mpsc::UnboundedReceiver<Command>) {
    let sign_in = match parse_sign_in(&secret) {
        Ok(sign_in) => sign_in,
        Err(error) => return shared.update(account, |s| (s.state, s.error) = (State::Offline, error)),
    };
    drop(secret);
    loop {
        let backend = Rc::new(Backend::new(shared.clone(), account, sign_in.clone()));
        let (tell, told) = mpsc::unbounded_channel();
        // (its tasks end with the session: a LocalSet of their own, dropped with it)
        let tasks = tokio::task::LocalSet::new();
        let ended = tasks.run_until(backend.clone().session(tell, told, &mut commands)).await;
        drop(tasks);
        backend.client.shutdown().await;
        match ended {
            Ok(End::Closed) => return,
            Ok(End::Again) => continue,
            Err(error) => shared.update(account, |s| (s.state, s.error) = (State::Offline, error)),
        }
        // (while offline a conversation the user reads is read here all the same; what is written waits)
        let wait = tokio::time::sleep(RETRY);
        tokio::pin!(wait);
        loop {
            tokio::select! {
                _ = &mut wait => break,
                command = commands.recv() => match command {
                    None => return,
                    Some(Command::MarkRead { conversation }) => backend.mark_read(conversation).await,
                    Some(_) => {},
                },
            }
        }
    }
}

enum End {
    /// The program is closing.
    Closed,
    /// The account's relays are other ones now: begin again.
    Again,
}

/// What the tasks of a session tell its loop.
enum Told {
    Relay(RelayUrl, RelayMessage<'static>),
    /// A relay gave what it holds, all of it or as far as it went, asked at this time.
    Held { url: RelayUrl, wraps: Vec<Signed>, all: Result<(), String>, asked_ms: i64 },
    /// The account publishes other relays than before.
    Moved,
}

/// What relays gave of what they hold, until all those waited for have.
#[derive(Default)]
struct Gathered {
    waited: HashSet<RelayUrl>,
    wraps: Vec<Signed>,
    /// Those that gave everything, and when they were asked.
    whole: Vec<(RelayUrl, i64)>,
}

/// What is known of a person from what they publish.
#[derive(Clone)]
struct Person {
    relays: Vec<RelayUrl>,
    asked: Instant,
}

/// A message on its way: kept so that a second try is the same message, and goes only where the
/// first did not reach.
struct Underway {
    rumor: UnsignedEvent,
    left: Vec<PublicKey>,
    reached: usize,
}

struct Backend {
    shared: Arc<Shared>,
    account: i64,
    keys: Keys,
    lookup: Vec<RelayUrl>,
    /// The account's own relays, where messages to it are.
    inbox: RefCell<Vec<RelayUrl>>,
    client: Client,
    people: RefCell<HashMap<PublicKey, Person>>,
    underway: RefCell<HashMap<i64, Underway>>,
    /// The wraps opened already, which several relays hold and give again.
    opened: RefCell<HashSet<EventId>>,
    /// Told when messages wait to be sent.
    flush: Notify,
    /// Told when someone was met whose name is not known.
    names: Notify,
    /// What went wrong with the sending, for the status bar; "" when nothing did.
    trouble: RefCell<String>,
    /// The account's own relays that were last seen connected, for the log.
    up: RefCell<BTreeSet<String>>,
    /// Until when what is received counts as read: an account's messages from before it was added here.
    read_until_ms: Cell<i64>,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// What a person calls themselves, as one short line.
fn clean(name: &str, max: usize) -> String {
    let line: String = name.chars().filter(|c| !c.is_control()).collect();
    let line = line.trim();
    if line.chars().count() <= max { line.to_owned() } else { line.chars().take(max - 1).chain(['…']).collect() }
}

/// What a key is shown as until its owner's name is known.
fn short(key: &PublicKey) -> String {
    let npub = key.to_bech32().unwrap_or_else(|_| key.to_hex());
    format!("{}…{}", &npub[..12], &npub[npub.len() - 4..])
}

/// The name in a published profile, if it has one.
fn profile_name(content: &str) -> Option<String> {
    let profile: serde_json::Value = serde_json::from_str(content).ok()?;
    ["name", "display_name"].iter().filter_map(|field| profile[field].as_str()).map(|name| clean(name, NAME_MAX)).find(|name| !name.is_empty())
}

/// The relays named by a list of kind 10050 ("relay" tags), or by one of kind 10002 those its owner
/// reads ("r" tags, but for the ones only written to). An address inside a private network counts only
/// when the account uses such relays itself: a list must not send this program knocking there.
fn listed(list: &Signed, private: bool) -> Vec<RelayUrl> {
    let urls = list.tags.iter().filter_map(|tag| match tag.as_slice() {
        [name, url, ..] if name == "relay" && list.kind == Kind::InboxRelays => RelayUrl::parse(url).ok(),
        [name, url, rest @ ..] if name == "r" && list.kind == Kind::RelayList && rest.first().is_none_or(|use_| use_ != "write") => RelayUrl::parse(url).ok(),
        _ => None,
    });
    let mut relays: Vec<RelayUrl> = vec![];
    for url in urls.filter(|url| private || !url.is_local_addr()) {
        if !relays.contains(&url) {
            relays.push(url);
        }
    }
    relays.truncate(MAX_RELAYS);
    relays
}

fn keeps(relay: &RelayUrl) -> bool {
    !LOSES.contains(&relay.as_str().trim_end_matches('/'))
}

/// Whom a rumor is between, but for the account; None when it was not meant for the account.
fn others(rumor: &UnsignedEvent, me: &PublicKey) -> Option<BTreeSet<PublicKey>> {
    let mut people: BTreeSet<PublicKey> = rumor.tags.iter().filter_map(|tag| match tag.as_slice() {
        [name, key, ..] if name == "p" => PublicKey::parse(key).ok(),
        _ => None,
    }).collect();
    if rumor.pubkey != *me && !people.is_empty() && !people.contains(me) {
        return None;
    }
    people.insert(rumor.pubkey);
    people.remove(me);
    Some(people)
}

/// The key a group is kept under: the same for the same people, in whatever order they are named.
fn room_key(me: &PublicKey, others: &BTreeSet<PublicKey>) -> String {
    let mut people = others.clone();
    people.insert(*me);
    let mut hash = Sha256::new();
    people.iter().for_each(|key| hash.update(key.as_bytes()));
    format!("room:{}", hex::encode(hash.finalize()))
}

fn tag<'a>(rumor: &'a UnsignedEvent, wanted: &str) -> Option<&'a str> {
    rumor.tags.iter().filter_map(|tag| match tag.as_slice() {
        [name, value, ..] if name == wanted => Some(value.as_str()),
        _ => None,
    }).last()
}

/// What a rumor says, as text.
fn words(rumor: &UnsignedEvent) -> Option<String> {
    match rumor.kind {
        Kind::PrivateDirectMessage => Some(rumor.content.clone()).filter(|t| !t.trim().is_empty()),
        kind if kind.as_u16() == 15 => {
            let what = match tag(rumor, "file-type").and_then(|t| t.split('/').next()) {
                Some("image") => "a picture",
                Some("video") => "a video",
                Some("audio") => "a recording",
                _ => "a file",
            };
            Some(format!("Sent {what}, which gink cannot show from Nostr yet."))
        },
        _ => None,
    }
}

/// What a relay holds for a filter, and whether it said that this was all of it.
async fn stored(relay: &Relay, filter: Filter) -> (Vec<Signed>, Result<(), String>) {
    let (mut events, id) = (vec![], SubscriptionId::generate());
    let mut messages = relay.notifications();
    if let Err(error) = relay.subscribe(filter).with_id(id.clone()).await {
        return (events, Err(text(error)));
    }
    let mut deadline = Instant::now() + ANSWER;
    let end = loop {
        match tokio::time::timeout_at(deadline, messages.next()).await {
            Err(_) => break Err("it did not answer".to_owned()),
            Ok(None) => break Err("the connection closed".to_owned()),
            Ok(Some(RelayNotification::AuthenticationFailed)) => break Err("it refused the sign-in".to_owned()),
            Ok(Some(RelayNotification::RelayStatus { status })) if status != RelayStatus::Connected => break Err("the connection broke".to_owned()),
            Ok(Some(RelayNotification::Message { message })) => match *message {
                RelayMessage::Event { subscription_id, event } if *subscription_id == id => {
                    events.push(event.into_owned());
                    deadline = Instant::now() + ANSWER;
                },
                RelayMessage::EndOfStoredEvents(ended) if *ended == id => break Ok(()),
                // (the library signs in then, and asks again)
                RelayMessage::Closed { message, .. } if message.starts_with("auth-required") => {},
                RelayMessage::Closed { subscription_id, message } if *subscription_id == id => break Err(clean(&message, 200)),
                _ => {},
            },
            Ok(Some(_)) => {},
        }
    };
    let _ = relay.unsubscribe(&id).await;
    (events, end)
}

/// Everything a relay holds for a filter, page by page back from the newest.
async fn stored_whole(relay: &Relay, filter: Filter) -> (Vec<Signed>, Result<(), String>) {
    let (mut wanted, mut held) = (filter.limit(PAGE), HashMap::new());
    let end = loop {
        let (page, end) = stored(relay, wanted.clone()).await;
        let (before, full) = (held.len(), page.len() >= PAGE);
        let oldest = page.iter().map(|e| e.created_at).min();
        held.extend(page.into_iter().map(|e| (e.id, e)));
        match oldest {
            Some(oldest) if end.is_ok() && held.len() > before => wanted = wanted.until(oldest),
            // (a whole page of one second, which the relay will not go past by itself)
            Some(oldest) if end.is_ok() && full && oldest.as_secs() > 0 => wanted = wanted.until(Timestamp::from(oldest.as_secs() - 1)),
            _ => break end,
        }
    };
    (held.into_values().collect(), end)
}

impl Backend {
    fn new(shared: Arc<Shared>, account: i64, sign_in: SignIn) -> Self {
        let client = ClientBuilder::new().authenticator(SignerAuthenticator::new(sign_in.keys.clone())).build();
        Self {
            shared,
            account,
            keys: sign_in.keys,
            lookup: sign_in.lookup,
            inbox: RefCell::new(sign_in.inbox),
            client,
            people: RefCell::default(),
            underway: RefCell::default(),
            opened: RefCell::default(),
            flush: Notify::new(),
            names: Notify::new(),
            trouble: RefCell::default(),
            up: RefCell::default(),
            read_until_ms: Cell::new(0),
        }
    }

    fn me(&self) -> PublicKey {
        self.keys.public_key()
    }

    async fn session(self: Rc<Self>, tell: mpsc::UnboundedSender<Told>, mut told: mpsc::UnboundedReceiver<Told>, commands: &mut mpsc::UnboundedReceiver<Command>) -> Result<End, String> {
        let (shared, account, me) = (self.shared.clone(), self.account, self.me());
        shared.update(account, |s| (s.state, s.error) = (State::Connecting, String::new()));
        shared.db.set_self_key(account, &me.to_hex()).await.map_err(text)?;
        self.meet(&me).await?;
        self.show_label().await?;
        // What the relays say waits for the loop below in a queue of its own, as the library drops
        // what is not taken from it in time.
        let (mut said, to) = (self.client.notifications(), tell.clone());
        tokio::task::spawn_local(async move {
            while let Some(notification) = said.next().await {
                if let ClientNotification::Message { relay_url, message } = notification
                    && to.send(Told::Relay(relay_url, *message)).is_err()
                {
                    return;
                }
            }
        });
        // The account's own relays: as published, else as they were the last time, else the usual ones.
        self.reach(&self.lookup, true).await;
        let held = shared.db.servers(account).await.map_err(text)?;
        let looked = self.look_up(vec![me]).await;
        let published = self.relays_of(&me);
        if !published.is_empty() {
            *self.inbox.borrow_mut() = published;
        } else if !held.is_empty() {
            *self.inbox.borrow_mut() = held.iter().filter_map(|(url, _)| RelayUrl::parse(url).ok()).collect();
        } else {
            looked?;
            crate::log::line("nostr: the account has published no relays for its messages, so the usual ones are asked");
        }
        let inbox = self.inbox.borrow().clone();
        shared.db.set_servers(account, &inbox.iter().map(RelayUrl::to_string).collect::<Vec<_>>()).await.map_err(text)?;
        if held.iter().all(|(_, synced)| *synced == 0) {
            self.read_until_ms.set(now_ms());
        }
        shared.update(account, |s| s.state = State::CatchingUp);
        self.reach(&inbox, true).await;
        for url in &inbox {
            self.listen(url.clone(), Duration::ZERO);
        }
        tokio::task::spawn_local(self.clone().keep_names(tell.clone()));
        tokio::task::spawn_local(self.clone().keep_sending());
        // Messages are shown in the order they came to be kept here, so what the relays hold is put
        // in order once all of them have given it.
        let mut gathering = Some(Gathered { waited: inbox.iter().cloned().collect(), ..Default::default() });
        let mut gathered_by = Instant::now() + GATHER;
        let mut asked: HashSet<RelayUrl> = HashSet::new();
        // (one that keeps refusing is asked less and less often)
        let mut refused: HashMap<RelayUrl, u32> = HashMap::new();
        let mut later = move |url: &RelayUrl| {
            let times = refused.entry(url.clone()).or_default();
            *times += 1;
            STALE.min(RETRY * (1 << (*times - 1).min(10)))
        };
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            let next_expiry = match shared.db.next_expiry(account).await.map_err(text)? {
                Some(at) => Duration::from_millis((at - now_ms()).max(0) as u64),
                None => STALE,
            };
            tokio::select! {
                Some(told) = told.recv() => match told {
                    Told::Relay(_, RelayMessage::Event { subscription_id, event }) if subscription_id.as_str() == LIVE => match &mut gathering {
                        Some(gathered) => gathered.wraps.push(event.into_owned()),
                        None => {
                            self.take(vec![event.into_owned()]).await?;
                            shared.update(account, |s| s.last_received_ms = now_ms());
                        },
                    },
                    // (from now on it tells of each message as it comes; what came before is asked for)
                    Told::Relay(url, RelayMessage::EndOfStoredEvents(id)) if id.as_str() == LIVE => {
                        if asked.insert(url.clone()) {
                            tokio::task::spawn_local(self.clone().catch_up(url, tell.clone()));
                        }
                    },
                    Told::Relay(url, RelayMessage::Closed { subscription_id, message }) if subscription_id.as_str() == LIVE && !message.starts_with("auth-required") => {
                        crate::log::line(&format!("nostr: {url} stopped giving messages: {}", clean(&message, 200)));
                        let after = later(&url);
                        self.listen(url, after);
                    },
                    Told::Relay(..) => {},
                    Told::Held { url, wraps, all, asked_ms } => {
                        asked.remove(&url);
                        let mut gathered = gathering.take().unwrap_or_default();
                        gathered.waited.remove(&url);
                        gathered.wraps.extend(wraps);
                        match all {
                            Ok(()) => {
                                gathered.whole.push((url, asked_ms));
                                gathered_by = gathered_by.min(Instant::now() + REST);
                            },
                            Err(error) => {
                                crate::log::line(&format!("nostr: {url} did not give all it holds: {error}"));
                                let after = later(&url);
                                self.listen(url, after);
                            },
                        }
                        if gathered.waited.is_empty() { self.keep(gathered).await? } else { gathering = Some(gathered) }
                    },
                    Told::Moved => return Ok(End::Again),
                },
                command = commands.recv() => match command {
                    None => return Ok(End::Closed),
                    Some(Command::Flush) => self.flush.notify_one(),
                    Some(Command::MarkRead { conversation }) => self.mark_read(conversation).await,
                    // (what Signal has and this has not: timers, changing groups, sessions, typing)
                    Some(_) => {},
                },
                // (a relay that is down holds nothing up; one that is giving what it holds is waited for)
                _ = tokio::time::sleep_until(gathered_by), if gathering.is_some() => {
                    let mut gathered = gathering.take().unwrap_or_default();
                    gathered.waited.retain(|url| asked.contains(url));
                    gathered_by = Instant::now() + REST;
                    if gathered.waited.is_empty() { self.keep(gathered).await? } else { gathering = Some(gathered) }
                },
                _ = tokio::time::sleep(next_expiry) => {
                    for conversation in shared.db.remove_expired(account, now_ms()).await.map_err(text)? {
                        shared.push(Event::ConversationChanged { account, conversation });
                    }
                },
                _ = tick.tick() => {},
            }
            self.show_state(gathering.is_some()).await;
        }
    }

    /// Shows whether messages can come: whether any of the account's own relays is connected.
    async fn show_state(&self, gathering: bool) {
        let inbox = self.inbox.borrow().clone();
        let up: BTreeSet<String> = self.connected(&inbox).await.iter().map(|relay| relay.url().to_string()).collect();
        if up != *self.up.borrow() {
            crate::log::line(&format!("nostr: connected to {} of the account's {} relays: {}", up.len(), inbox.len(), up.iter().cloned().collect::<Vec<_>>().join(" ")));
        }
        let (state, error) = match (up.len(), gathering) {
            (0, false) => (State::Offline, format!("none of the account's {} relays can be reached", inbox.len())),
            (_, true) => (State::CatchingUp, String::new()),
            _ => (State::Online, self.trouble.borrow().clone()),
        };
        self.up.replace(up);
        let shown = self.shared.statuses.lock().unwrap().get(&self.account).is_some_and(|s| s.state == state && s.error == error);
        if !shown {
            self.shared.update(self.account, |s| (s.state, s.error) = (state, error));
        }
    }

    /// Those of these relays that are connected.
    async fn connected(&self, urls: &[RelayUrl]) -> Vec<Relay> {
        self.client.relays().all().await.into_iter().filter(|(url, relay)| urls.contains(url) && relay.status() == RelayStatus::Connected).map(|(_, relay)| relay).collect()
    }

    /// Begins connecting to relays: for good, or until the connection next breaks.
    async fn reach(&self, urls: &[RelayUrl], for_good: bool) {
        for url in urls {
            if self.client.add_relay(url).reconnect(for_good).await.is_err() {
                continue;
            }
            if let Ok(Some(relay)) = self.client.relay(url).await
                && matches!(relay.status(), RelayStatus::Initialized | RelayStatus::Terminated)
            {
                relay.connect();
            }
        }
    }

    /// Has a relay tell of each message as it comes, from when it is connected.
    fn listen(self: &Rc<Self>, url: RelayUrl, after: Duration) {
        let backend = self.clone();
        tokio::task::spawn_local(async move {
            tokio::time::sleep(after).await;
            // (all but the newest of those it holds already are asked for apart, to have them in order)
            let wanted = Filter::new().kind(Kind::GiftWrap).pubkey(backend.me()).since(Timestamp::from(Timestamp::now().as_secs().saturating_sub(LOOKBACK_S))).limit(1);
            while let Ok(Some(relay)) = backend.client.relay(&url).await {
                relay.wait_for_connection(STALE).await;
                if relay.status() == RelayStatus::Connected && relay.subscribe(wanted.clone()).with_id(SubscriptionId::new(LIVE)).await.is_ok() {
                    return;
                }
                tokio::time::sleep(REST).await;
            }
        });
    }

    /// Asks a relay for the messages it got since it last gave everything.
    async fn catch_up(self: Rc<Self>, url: RelayUrl, tell: mpsc::UnboundedSender<Told>) {
        let asked_ms = now_ms();
        let synced = self.shared.db.servers(self.account).await.unwrap_or_default().into_iter().find(|(held, _)| held == url.as_str()).map_or(0, |(_, at)| at);
        let mut wanted = Filter::new().kind(Kind::GiftWrap).pubkey(self.me());
        if synced > 0 {
            wanted = wanted.since(Timestamp::from((synced as u64 / 1000).saturating_sub(LOOKBACK_S)));
        }
        let (wraps, all) = match self.client.relay(&url).await {
            Ok(Some(relay)) => stored_whole(&relay, wanted).await,
            _ => (vec![], Err("it is not connected".into())),
        };
        let _ = tell.send(Told::Held { url, wraps, all, asked_ms });
    }

    /// Keeps what was gathered, and notes which relays need not give it again.
    async fn keep(&self, gathered: Gathered) -> Result<(), String> {
        self.take(gathered.wraps).await?;
        for (url, asked_ms) in gathered.whole {
            self.shared.db.set_synced(self.account, url.as_str(), asked_ms).await.map_err(text)?;
        }
        self.names.notify_one();
        Ok(())
    }

    /// Opens wraps and keeps the messages in them, oldest first.
    async fn take(&self, wraps: Vec<Signed>) -> Result<(), String> {
        let mut rumors = vec![];
        for wrap in wraps {
            if wrap.kind != Kind::GiftWrap || !self.opened.borrow_mut().insert(wrap.id) {
                continue;
            }
            // (the seal is signed by whoever sent it, and what is in it must be theirs: without
            // that anyone could write in another's name)
            match UnwrappedGift::from_gift_wrap(&self.keys, &wrap) {
                Ok(gift) if gift.rumor.pubkey == gift.sender => {
                    let mut rumor = gift.rumor;
                    // (its name is counted from what it says, not taken from it)
                    rumor.id = None;
                    rumor.ensure_id();
                    rumors.push(rumor);
                },
                _ => {},
            }
        }
        rumors.sort_by_key(|rumor| rumor.created_at);
        for rumor in rumors {
            self.store(&rumor).await?;
        }
        Ok(())
    }

    async fn store(&self, rumor: &UnsignedEvent) -> Result<(), String> {
        let (db, account, me) = (&self.shared.db, self.account, self.me());
        let (Some(id), Some(others), Some(words)) = (rumor.id.map(|id| id.to_hex()), others(rumor, &me), words(rumor)) else { return Ok(()) };
        if db.message_by_remote_id(account, &id).await.map_err(text)?.is_some() {
            return Ok(());
        }
        let (now, at_s) = (now_ms(), rumor.created_at.as_secs() as i64);
        // (a clock that runs ahead does not put a message in the future)
        let sent_ms = (at_s * 1000).min(now);
        let expires_ms = tag(rumor, "expiration").and_then(|t| t.parse::<i64>().ok()).map(|s| s.saturating_mul(1000));
        if expires_ms.is_some_and(|at| at <= now) {
            return Ok(());
        }
        for person in others.iter().chain([&rumor.pubkey]) {
            self.meet(person).await?;
        }
        let (conversation, made) = self.conversation(&others, tag(rumor, "subject").map(|s| clean(s, TITLE_MAX)).unwrap_or_default(), sent_ms).await?;
        let (outgoing, from) = (rumor.pubkey == me, rumor.pubkey.to_hex());
        let changed = if outgoing {
            self.accept(conversation, &others).await?
        } else {
            db.hold_if_unasked(conversation, &from).await.map_err(text)?
        };
        if made || changed {
            self.shared.push(Event::Conversations);
        }
        // (a reply names what it answers in an "e" tag, or as a quote in a "q" tag)
        let answered = match tag(rumor, "e").or_else(|| tag(rumor, "q")) {
            Some(answered) => db.message_by_remote_id(account, answered).await.map_err(text)?.filter(|m| m.conversation == conversation),
            None => None,
        };
        let quote = answered.as_ref().map(|m| (m.sender.as_str(), &m.text[..m.text.floor_char_boundary(crate::signal::QUOTE_MAX)], m.sent_ms));
        let sender = if outgoing { "" } else { from.as_str() };
        let read = (outgoing || sent_ms < self.read_until_ms.get()).then_some(now);
        // (Nostr's times are whole seconds: those of one second are told apart by the milliseconds after it)
        for at in sent_ms..sent_ms + 1000 {
            let message = NewMessage { conversation, outgoing, sender, sent_ms: at, received_ms: now, text: &words, kind: 0, quote, expire_s: 0, expire_start_ms: read };
            let Some(message) = db.add_message(&message).await.map_err(text)? else { continue };
            db.set_remote_id(message, &id).await.map_err(text)?;
            if let Some(at) = expires_ms {
                db.set_expires(message, at).await.map_err(text)?;
            }
            self.shared.push(Event::Message { account, conversation, message });
            break;
        }
        // (only now, as who is asked about are those the account has conversations with)
        if others.iter().any(|person| !self.people.borrow().contains_key(person)) {
            self.names.notify_one();
        }
        Ok(())
    }

    /// The conversation with these people, made if missing; a group takes the name a newer message
    /// gives it. Returns whether it was made or renamed.
    async fn conversation(&self, others: &BTreeSet<PublicKey>, subject: String, at_ms: i64) -> Result<(i64, bool), String> {
        let (db, account, me) = (&self.shared.db, self.account, self.me());
        if others.len() < 2 {
            let title = match others.first() {
                Some(other) => db.person_name(account, &other.to_hex()).await.map_err(text)?,
                None => "Note to Self".into(),
            };
            return db.conversation(account, &others.first().unwrap_or(&me).to_hex(), DIRECT, &title).await.map_err(text);
        }
        let key = room_key(&me, others);
        if let Some((id, _)) = db.conversation_by_key(account, &key).await.map_err(text)? {
            let newer = !subject.is_empty() && at_ms >= db.newest_ms(id).await.map_err(text)?;
            return db.conversation(account, &key, GROUP, if newer { &subject } else { "" }).await.map_err(text);
        }
        let (id, _) = db.conversation(account, &key, GROUP, &subject).await.map_err(text)?;
        db.set_members(id, &others.iter().chain([&me]).map(|p| p.to_hex()).collect::<Vec<_>>()).await.map_err(text)?;
        if subject.is_empty() {
            let title = self.names_of(id).await?;
            db.conversation(account, &key, GROUP, &title).await.map_err(text)?;
        }
        Ok((id, true))
    }

    /// What a group nobody named is called: the names of the others in it.
    async fn names_of(&self, conversation: i64) -> Result<String, String> {
        let me = self.me().to_hex();
        let members = self.shared.db.members(conversation).await.map_err(text)?;
        let names: Vec<String> = members.into_iter().filter(|(key, _)| *key != me).map(|(_, name)| name).collect();
        Ok(clean(&names.join(", "), TITLE_MAX))
    }

    /// The account's owner has written in a conversation, so it is no request.
    async fn accept(&self, conversation: i64, others: &BTreeSet<PublicKey>) -> Result<bool, String> {
        if let (1, Some(other)) = (others.len(), others.first()) {
            return self.shared.db.accept_person(self.account, &other.to_hex()).await.map_err(text);
        }
        self.shared.db.accept_conversation(conversation).await.map_err(text)
    }

    async fn mark_read(&self, conversation: i64) {
        if self.shared.db.mark_read(conversation, now_ms()).await.is_ok_and(|read| !read.is_empty()) {
            self.shared.push(Event::Listed { account: self.account, conversation });
        }
    }

    /// Notes a person, by the short form of their key until their name is known.
    async fn meet(&self, person: &PublicKey) -> Result<(), String> {
        let key = person.to_hex();
        if self.shared.db.person_name(self.account, &key).await.map_err(text)?.is_empty() {
            self.shared.db.person(self.account, &key, &short(person)).await.map_err(text)?;
        }
        Ok(())
    }

    async fn show_label(&self) -> Result<(), String> {
        let label = self.shared.db.person_name(self.account, &self.me().to_hex()).await.map_err(text)?;
        self.shared.db.set_account_label(self.account, &label).await.map_err(text)?;
        self.shared.update(self.account, |s| s.label = label);
        Ok(())
    }

    fn relays_of(&self, person: &PublicKey) -> Vec<RelayUrl> {
        self.people.borrow().get(person).map(|p| p.relays.clone()).unwrap_or_default()
    }

    /// Asks the relays for these people's names and for the relays they get messages on. Fails when none answers.
    async fn look_up(&self, people: Vec<PublicKey>) -> Result<(), String> {
        let mut relays = self.lookup.clone();
        relays.extend(self.inbox.borrow().iter().filter(|url| !self.lookup.contains(url)).cloned());
        let wanted = Filter::new().kinds([Kind::Metadata, Kind::RelayList, Kind::InboxRelays]).authors(people.iter().copied());
        let mut answers: futures::stream::FuturesUnordered<_> = relays.iter().map(|url| {
            let wanted = wanted.clone();
            async move {
                let Ok(Some(relay)) = self.client.relay(url).await else { return Err("not a relay in use".to_owned()) };
                relay.wait_for_connection(ANSWER).await;
                let (events, end) = stored(&relay, wanted).await;
                end.map(|()| events)
            }
        }).collect();
        let (mut newest, mut answered, mut until) = (HashMap::<(PublicKey, Kind), Signed>::new(), false, Instant::now() + 2 * ANSWER);
        while let Ok(Some(answer)) = tokio::time::timeout_at(until, answers.next()).await {
            let Ok(events) = answer else { continue };
            if !answered {
                (answered, until) = (true, Instant::now() + REST);
            }
            for event in events.into_iter().filter(|e| people.contains(&e.pubkey)) {
                let held = newest.entry((event.pubkey, event.kind)).or_insert_with(|| event.clone());
                if event.created_at > held.created_at {
                    *held = event;
                }
            }
        }
        if !answered {
            return Err("no Nostr relay answered".into());
        }
        let private = self.lookup.iter().any(RelayUrl::is_local_addr);
        let mut names = vec![];
        for person in people {
            let list = |kind| newest.get(&(person, kind)).map(|list| listed(list, private)).filter(|relays| !relays.is_empty());
            // (what a relay does not tell now does not undo what was told before)
            let relays = list(Kind::InboxRelays).or_else(|| list(Kind::RelayList)).unwrap_or_else(|| self.relays_of(&person));
            self.people.borrow_mut().insert(person, Person { relays, asked: Instant::now() });
            if let Some(name) = newest.get(&(person, Kind::Metadata)).and_then(|profile| profile_name(&profile.content)) {
                names.push((person.to_hex(), name));
            }
        }
        self.rename(names).await
    }

    /// Takes the names people give themselves now, and has their conversations called by them.
    async fn rename(&self, names: Vec<(String, String)>) -> Result<(), String> {
        let (db, account, me) = (&self.shared.db, self.account, self.me().to_hex());
        // (the groups called by their members' names, which change with them)
        let mut unnamed = vec![];
        for (id, key) in db.conversation_keys(account, GROUP).await.map_err(text)? {
            let title = db.conversation_by_key(account, &key).await.map_err(text)?.map(|(_, title)| title);
            if title == Some(self.names_of(id).await?) {
                unnamed.push((id, key));
            }
        }
        let mut changed = false;
        for (key, name) in names {
            if db.person(account, &key, &name).await.map_err(text)? {
                changed = true;
                if key == me { self.show_label().await? } else { db.rename_conversation(account, &key, &name).await.map_err(text)? }
            }
        }
        if changed {
            for (id, key) in unnamed {
                db.rename_conversation(account, &key, &self.names_of(id).await?).await.map_err(text)?;
                self.shared.push(Event::ConversationChanged { account, conversation: id });
            }
            for (id, _) in db.conversation_keys(account, DIRECT).await.map_err(text)? {
                self.shared.push(Event::ConversationChanged { account, conversation: id });
            }
            self.shared.push(Event::Conversations);
        }
        Ok(())
    }

    /// Everybody the account has a conversation with, itself included.
    async fn everybody(&self) -> Result<BTreeSet<PublicKey>, String> {
        let mut people = BTreeSet::from([self.me()]);
        for (_, key) in self.shared.db.conversation_keys(self.account, DIRECT).await.map_err(text)? {
            people.extend(PublicKey::from_hex(&key));
        }
        for (id, _) in self.shared.db.conversation_keys(self.account, GROUP).await.map_err(text)? {
            people.extend(self.shared.db.members(id).await.map_err(text)?.iter().filter_map(|(key, _)| PublicKey::from_hex(key).ok()));
        }
        Ok(people)
    }

    /// Looks up whoever has not been for a while: at once when someone new is met.
    async fn keep_names(self: Rc<Self>, tell: mpsc::UnboundedSender<Told>) {
        loop {
            tokio::select! {
                _ = self.names.notified() => {},
                _ = tokio::time::sleep(STALE) => {},
            }
            let due: Vec<PublicKey> = self.everybody().await.unwrap_or_default().into_iter().filter(|person| self.people.borrow().get(person).is_none_or(|p| p.asked.elapsed() >= STALE)).collect();
            for some in due.chunks(100) {
                if let Err(error) = self.look_up(some.to_vec()).await {
                    crate::log::line(&format!("nostr: names were not looked up: {error}"));
                }
            }
            let mine = self.relays_of(&self.me());
            if !mine.is_empty() && mine != *self.inbox.borrow() {
                let _ = tell.send(Told::Moved);
                return;
            }
        }
    }

    /// Sends what waits in the database, now and whenever told, and again a while after a failure.
    async fn keep_sending(self: Rc<Self>) {
        let mut failures = 0;
        loop {
            match self.send_waiting().await {
                Ok(()) => (failures, _) = (0, self.trouble.replace(String::new())),
                Err(error) => (failures, _) = (failures + 1, self.trouble.replace(error)),
            }
            let again = if failures == 0 { STALE } else { Duration::from_secs(10 << failures.min(5)) };
            tokio::select! {
                _ = self.flush.notified() => {},
                _ = tokio::time::sleep(again) => {},
            }
        }
    }

    async fn send_waiting(&self) -> Result<(), String> {
        let mut trouble = Ok(());
        for waiting in self.shared.db.waiting(self.account).await.map_err(text)? {
            let (message, conversation) = (waiting.id, waiting.conversation);
            match self.send(waiting).await {
                Ok(missed) => {
                    self.shared.db.mark_sent(message, 0, now_ms()).await.map_err(text)?;
                    if !missed.is_empty() {
                        trouble = Err(format!("a message did not go to {}: no relays are published for messages to them", missed.join(", ")));
                    }
                },
                Err(Failed::Offline(error)) => trouble = Err(error),
                Err(Failed::Now(error)) => {
                    crate::log::line(&format!("nostr: a message was not sent: {error}"));
                    self.shared.db.send_failed(message, TRIES).await.map_err(text)?;
                    trouble = Err(error);
                },
                Err(Failed::ForGood(error)) => {
                    self.shared.db.send_failed(message, 1).await.map_err(text)?;
                    trouble = Err(error);
                },
            }
            self.shared.push(Event::MessageChanged { account: self.account, conversation, message });
        }
        trouble
    }

    /// Sends one message to everybody it is for that it has not reached yet, and a copy to the
    /// account's own relays. Returns the names of those in a group who publish no relays to send it to.
    async fn send(&self, waiting: Waiting) -> Result<Vec<String>, Failed> {
        let later = |error: String| Failed::Now(error);
        let db = &self.shared.db;
        if !self.underway.borrow().contains_key(&waiting.id) {
            let begun = self.begin(&waiting).await.map_err(later)?;
            self.underway.borrow_mut().insert(waiting.id, begun);
        }
        let (rumor, left) = self.underway.borrow().get(&waiting.id).map(|u| (u.rumor.clone(), u.left.clone())).expect("it was put there");
        let unknown: Vec<PublicKey> = left.iter().filter(|person| self.relays_of(person).is_empty() && **person != self.me()).copied().collect();
        if !unknown.is_empty() {
            self.look_up(unknown).await.map_err(Failed::Offline)?;
        }
        let copies = left.iter().map(|person| {
            let rumor = rumor.clone();
            async move { (*person, self.send_copy(person, rumor).await) }
        });
        let results: Vec<(PublicKey, Result<bool, String>)> = futures::stream::iter(copies).buffer_unordered(COPIES).collect().await;
        let (mut nowhere, mut failed) = (vec![], None);
        for (person, result) in results {
            match result {
                Ok(true) => {
                    if let Some(u) = self.underway.borrow_mut().get_mut(&waiting.id) {
                        u.left.retain(|p| *p != person);
                        u.reached += usize::from(person != self.me());
                    }
                },
                result => {
                    let name = db.person_name(self.account, &person.to_hex()).await.map_err(|e| later(text(e)))?;
                    match result {
                        Err(error) => failed = Some(if person == self.me() { format!("the account's own relays did not take its copy: {error}") } else { format!("{name} was not reached: {error}") }),
                        _ => nowhere.push(name),
                    }
                },
            }
        }
        if let Some(error) = failed {
            // (without any connection it is not the message's fault, and does not count against it)
            let any = self.client.relays().all().await.values().any(|relay| relay.status() == RelayStatus::Connected);
            return Err(if any { Failed::Now(error) } else { Failed::Offline("no Nostr relay can be reached".into()) });
        }
        let reached = self.underway.borrow_mut().remove(&waiting.id).map_or(0, |u| u.reached);
        if reached == 0 && !nowhere.is_empty() {
            return Err(Failed::ForGood(format!("{} cannot be written to: no relays are published for messages to them", nowhere.join(", "))));
        }
        Ok(nowhere)
    }

    /// Makes a waiting message's rumor, which is the same one again if the program ended before it was sent.
    async fn begin(&self, waiting: &Waiting) -> Result<Underway, String> {
        let (db, me) = (&self.shared.db, self.me());
        if !db.files(waiting.id).await.map_err(text)?.is_empty() {
            return Err("files cannot be sent on Nostr yet".into());
        }
        let mut others: BTreeSet<PublicKey> = if waiting.kind == GROUP {
            db.members(waiting.conversation).await.map_err(text)?.iter().filter_map(|(key, _)| PublicKey::from_hex(key).ok()).collect()
        } else {
            PublicKey::from_hex(&waiting.key).into_iter().collect()
        };
        others.remove(&me);
        let mut tags: Vec<Tag> = others.iter().map(|person| Tag::public_key(*person)).collect();
        if others.len() != 1 {
            // (0xchat knows a group by these tags alone, so the account is in them)
            tags.push(Tag::public_key(me));
        }
        if waiting.quote_sender.is_some()
            && let Some(answered) = db.message_at(self.account, waiting.quote_sender.as_deref().unwrap_or(""), waiting.quote_ms).await.map_err(text)?
            && let Some(id) = db.remote_id(answered.id).await.map_err(text)?
        {
            tags.push(Tag::parse(["e", &id, ""]).map_err(text)?);
        }
        if waiting.kind == GROUP {
            let title = db.conversation_by_key(self.account, &waiting.key).await.map_err(text)?.map(|(_, title)| title).unwrap_or_default();
            if !title.is_empty() && title != self.names_of(waiting.conversation).await? {
                tags.push(Tag::parse(["subject", &title]).map_err(text)?);
            }
        }
        let mut rumor = EventBuilder::new(Kind::PrivateDirectMessage, waiting.text.as_str()).tags(tags).custom_created_at(Timestamp::from(waiting.sent_ms as u64 / 1000)).finalize_unsigned(me);
        rumor.ensure_id();
        // (noted before it is sent, so that the copy that comes back is known)
        if let Some(id) = rumor.id {
            db.set_remote_id(waiting.id, &id.to_hex()).await.map_err(text)?;
        }
        if self.accept(waiting.conversation, &others).await? {
            self.shared.push(Event::Conversations);
        }
        Ok(Underway { rumor, left: others.into_iter().chain([me]).collect(), reached: usize::from(waiting.key == me.to_hex()) })
    }

    /// Puts a person's copy on their relays. Returns false when they publish none.
    async fn send_copy(&self, person: &PublicKey, rumor: UnsignedEvent) -> Result<bool, String> {
        let relays = if *person == self.me() { self.inbox.borrow().clone() } else { self.relays_of(person) };
        if relays.is_empty() {
            return Ok(false);
        }
        self.reach(&relays, false).await;
        // (when none was connected yet, the others are given a moment after the first)
        let until = Instant::now() + ANSWER;
        let mut up = self.connected(&relays).await;
        if up.is_empty() {
            while up.is_empty() && Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(50)).await;
                up = self.connected(&relays).await;
            }
            if !up.is_empty() && up.len() < relays.len() {
                tokio::time::sleep(REST / 2).await;
                up = self.connected(&relays).await;
            }
        }
        if up.is_empty() {
            return Err("none of their relays can be reached".into());
        }
        let wrap = GiftWrapBuilder::new(*person, rumor).finalize(&self.keys).map_err(text)?;
        let sent = self.client.send_event(&wrap).to(up.iter().map(|relay| relay.url().clone())).ok_timeout(ANSWER).await.map_err(text)?;
        if !sent.success.keys().any(|url| keeps(url)) {
            if let Some(url) = sent.success.keys().next() {
                return Err(format!("only {url} took it, which loses private messages"));
            }
            return Err(sent.failed.into_iter().map(|(url, error)| format!("{url}: {}", clean(&error, 200))).collect::<Vec<_>>().join("; "));
        }
        Ok(true)
    }
}

/// Why a message was not sent: for want of any connection, for now, or because it cannot be.
enum Failed {
    Offline(String),
    Now(String),
    ForGood(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::shared::{Status, Wake};
    use nostr_sdk::local_relay::{LocalRelay, LocalRelayBuilder, RateLimit};

    #[test]
    fn a_key_signs_in_and_a_wrong_one_is_not_repeated() {
        let keys = Keys::generate();
        let nsec = keys.secret_key().to_bech32().unwrap();
        assert_eq!(public_key(&nsec), Ok(keys.public_key().to_hex()));
        assert_eq!(public_key(&format!(" {} \n", keys.secret_key().to_secret_hex())), Ok(keys.public_key().to_hex()));
        let own = parse_sign_in(&format!("{nsec} ws://127.0.0.1:7777")).unwrap();
        assert_eq!((own.lookup.len(), own.inbox.len()), (1, 1));
        let error = public_key(&nsec[..40]).unwrap_err();
        assert!(!error.contains(&nsec[5..20]), "{error}");
        assert!(public_key(&keys.public_key().to_bech32().unwrap()).is_err());
    }

    #[test]
    fn a_group_is_the_people_in_it() {
        let [me, a, b] = [0; 3].map(|_| Keys::generate().public_key());
        let rumor = |from: PublicKey, to: &[PublicKey]| EventBuilder::new(Kind::PrivateDirectMessage, "x").tags(to.iter().map(|p| Tag::public_key(*p))).finalize_unsigned(from);
        assert_eq!(others(&rumor(a, &[me]), &me), Some(BTreeSet::from([a])));
        assert_eq!(others(&rumor(me, &[a]), &me), Some(BTreeSet::from([a])));
        assert_eq!(others(&rumor(me, &[me]), &me), Some(BTreeSet::new()));
        assert_eq!(others(&rumor(a, &[]), &me), Some(BTreeSet::from([a])));
        // (one sent on that was between other people)
        assert_eq!(others(&rumor(a, &[b]), &me), None);
        let (from_a, from_me) = (others(&rumor(a, &[b, me]), &me).unwrap(), others(&rumor(me, &[me, b, a]), &me).unwrap());
        assert_eq!(room_key(&me, &from_a), room_key(&me, &from_me));
        assert_ne!(room_key(&me, &from_a), room_key(&me, &BTreeSet::from([a])));
    }

    #[test]
    fn a_list_names_the_relays_a_person_reads() {
        let keys = Keys::generate();
        let list = |kind: Kind, tags: &[&[&str]]| EventBuilder::new(kind, "").tags(tags.iter().map(|t| Tag::parse(t.iter().copied()).unwrap())).finalize(&keys).unwrap();
        let inbox = list(Kind::InboxRelays, &[&["relay", "wss://a.example"], &["relay", "wss://a.example"], &["relay", "ws://192.168.1.4"], &["relay", "nonsense"]]);
        assert_eq!(listed(&inbox, false), [RelayUrl::parse("wss://a.example").unwrap()]);
        assert_eq!(listed(&inbox, true).len(), 2);
        let general = list(Kind::RelayList, &[&["r", "wss://both.example"], &["r", "wss://out.example", "write"], &["r", "wss://in.example", "read"]]);
        assert_eq!(listed(&general, false).len(), 2);
    }

    #[test]
    fn a_relay_that_loses_messages_does_not_count() {
        assert!(!keeps(&RelayUrl::parse("wss://relay.damus.io/").unwrap()));
        assert!(INBOX.iter().all(|url| keeps(&RelayUrl::parse(url).unwrap())));
    }

    #[test]
    fn names_are_one_short_line() {
        assert_eq!(profile_name(r#"{"name":" An\u0007na\n","display_name":"x"}"#).as_deref(), Some("Anna"));
        assert_eq!(profile_name(r#"{"name":"","display_name":"Ann"}"#).as_deref(), Some("Ann"));
        assert_eq!(profile_name("[]"), None);
        assert_eq!(clean(&"é".repeat(90), 10).chars().count(), 10);
    }

    async fn relay() -> (LocalRelay, String) {
        loop {
            // (its own limits, on how much one person may write and ask in a minute, are for strangers)
            let relay = LocalRelayBuilder::default().rate_limit(RateLimit { max_reqs: 500, notes_per_minute: 100_000 }).messages_per_minute(100_000).queries_per_minute(100_000).build();
            if relay.run().await.is_ok() {
                let url = relay.url().await.to_string();
                return (relay, url);
            }
        }
    }

    /// Another person's program: it publishes and wraps with the library alone.
    struct Peer {
        keys: Keys,
        client: Client,
    }

    impl Peer {
        async fn new(url: &str, name: &str) -> Self {
            let keys = Keys::generate();
            let client = ClientBuilder::new().build();
            client.add_relay(url).await.unwrap();
            let tried = client.try_connect().timeout(ANSWER).await;
            assert!(tried.failed.is_empty(), "{:?}", tried.failed);
            let peer = Self { keys, client };
            peer.publish(EventBuilder::new(Kind::Metadata, format!("{{\"name\":\"{name}\"}}"))).await;
            peer.publish(EventBuilder::new(Kind::InboxRelays, "").tag(Tag::parse(["relay", url]).unwrap())).await;
            peer
        }

        fn key(&self) -> PublicKey {
            self.keys.public_key()
        }

        async fn publish(&self, event: EventBuilder) {
            let sent = self.client.send_event(&event.finalize(&self.keys).unwrap()).await.unwrap();
            assert!(!sent.success.is_empty(), "{:?}", sent.failed);
        }

        async fn write(&self, to: &[PublicKey], text: &str, at_s: u64, more: &[[&str; 2]]) -> UnsignedEvent {
            let tags = to.iter().map(|p| Tag::public_key(*p)).chain(more.iter().map(|t| Tag::parse(*t).unwrap()));
            let mut rumor = EventBuilder::new(Kind::PrivateDirectMessage, text).tags(tags).custom_created_at(Timestamp::from(at_s)).finalize_unsigned(self.key());
            rumor.ensure_id();
            for person in to {
                let wrap = GiftWrapBuilder::new(*person, rumor.clone()).finalize(&self.keys).unwrap();
                assert!(!self.client.send_event(&wrap).await.unwrap().success.is_empty());
            }
            rumor
        }

        /// What was written to this person and has come, oldest first.
        async fn got(&self) -> Vec<UnsignedEvent> {
            let wraps = self.client.fetch_events(Filter::new().kind(Kind::GiftWrap).pubkey(self.key())).await.unwrap();
            let mut got: Vec<_> = wraps.into_iter().map(|wrap| UnwrappedGift::from_gift_wrap(&self.keys, &wrap).unwrap().rumor).collect();
            got.sort_by_key(|r| r.created_at);
            got
        }
    }

    struct Account {
        shared: Arc<Shared>,
        id: i64,
        commands: mpsc::UnboundedSender<Command>,
    }

    impl Account {
        /// Starts an account as the program does, on a database in `dir`, which it is made in if missing.
        async fn start(dir: &std::path::Path, sign_in: &str) -> Self {
            std::fs::create_dir_all(dir).unwrap();
            let db = Db::open(&dir.join("test.db"), &[7; 32]).await.unwrap();
            let id = match db.accounts().await.unwrap().first() {
                Some(account) => account.id,
                None => db.add_account("nostr", sign_in).await.unwrap(),
            };
            let status = Status { protocol: "nostr", label: String::new(), state: State::Connecting, last_received_ms: 0, undecryptable: 0, error: String::new() };
            let shared = Arc::new(Shared {
                db,
                dir: dir.into(),
                key: [7; 32],
                events: Default::default(),
                statuses: std::sync::Mutex::new([(id, status)].into()),
                wake: Wake(None, std::ptr::null_mut()),
                fetch: Default::default(),
                pictures: Default::default(),
                pictures_due: Default::default(),
            });
            let commands = spawn(shared.clone(), id, sign_in.to_owned());
            Self { shared, id, commands }
        }

        fn state(&self) -> (State, String) {
            let statuses = self.shared.statuses.lock().unwrap();
            (statuses[&self.id].state, statuses[&self.id].error.clone())
        }

        async fn online(&self) {
            until("online", async || self.state().0 == State::Online).await;
        }

        async fn titled(&self, title: &str) -> Option<crate::db::Conversation> {
            self.shared.db.conversations().await.unwrap().into_iter().find(|c| c.title == title)
        }

        async fn texts(&self, title: &str) -> Vec<String> {
            let Some(conversation) = self.titled(title).await else { return vec![] };
            self.shared.db.messages(conversation.id, i64::MAX, 100).await.unwrap().into_iter().map(|m| m.text).collect()
        }

        async fn say(&self, title: &str, text: &str, answering: Option<&str>) -> i64 {
            let conversation = self.titled(title).await.unwrap().id;
            let messages = self.shared.db.messages(conversation, i64::MAX, 100).await.unwrap();
            let answered = match answering {
                Some(text) => self.shared.db.message(messages.iter().find(|m| m.text == text).unwrap().id).await.unwrap(),
                None => None,
            };
            let quote = answered.as_ref().map(|m| (m.sender.as_str(), m.text.as_str(), m.sent_ms));
            let id = self.shared.db.enqueue(conversation, text, now_ms(), quote, "").await.unwrap();
            self.commands.send(Command::Flush).ok().unwrap();
            id
        }
    }

    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        for _ in 0..600 {
            if done().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("not within 30 s: {what}");
    }

    fn folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gink-nostr-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn people_and_groups_are_written_with_both_ways() {
        let (_relay, url) = relay().await;
        let dir = folder("talk");
        let (bob, carol) = (Peer::new(&url, "Bob").await, Peer::new(&url, "Carol").await);
        let keys = Keys::generate();
        let (me, sign_in) = (keys.public_key(), format!("{} {url}", keys.secret_key().to_bech32().unwrap()));
        let now = Timestamp::now().as_secs();
        // Written before the account was added here, and given by the relay in no order: read, and oldest first.
        for (i, text) in ["one", "two", "three"].iter().enumerate() {
            bob.write(&[me], text, now - 300 + i as u64, &[]).await;
        }
        let account = Account::start(&dir, &sign_in).await;
        account.online().await;
        until("Bob's messages and name", async || account.texts("Bob").await == ["one", "two", "three"]).await;
        let held = account.titled("Bob").await.unwrap();
        assert!(held.request, "someone who wrote unasked is a request");
        assert_eq!(held.unread, 0);

        // One that comes now is unread, and an answer to it names it and accepts him.
        let now = Timestamp::now().as_secs() + 1;
        let asked = bob.write(&[me], "are you there?", now, &[]).await;
        until("a message as it comes", async || account.titled("Bob").await.unwrap().unread == 1).await;
        account.say("Bob", "yes", Some("are you there?")).await;
        until("the answer", async || bob.got().await.iter().any(|r| r.content == "yes")).await;
        let answer = bob.got().await.pop().unwrap();
        assert_eq!((tag(&answer, "e"), tag(&answer, "p")), (Some(asked.id.unwrap().to_hex().as_str()), Some(bob.key().to_hex().as_str())));
        assert_eq!(answer.pubkey, me);
        until("the request accepted", async || !account.titled("Bob").await.unwrap().request).await;

        // His answer to that shows what it answers.
        bob.write(&[me], "good", now + 1, &[["e", &answer.id.unwrap().to_hex()]]).await;
        until("a quote", async || {
            let id = account.titled("Bob").await.unwrap().id;
            account.shared.db.messages(id, i64::MAX, 1).await.unwrap()[0].reply_text == "yes"
        }).await;

        // A group is called by its people until someone names it; one from a person known is no request.
        bob.write(&[me, carol.key(), bob.key()], "hello both", now + 2, &[]).await;
        until("the group", async || account.texts("Bob, Carol").await == ["hello both"]).await;
        assert!(!account.titled("Bob, Carol").await.unwrap().request);
        bob.write(&[me, carol.key(), bob.key()], "now it has a name", now + 3, &[["subject", "Trip"]]).await;
        until("the group's name", async || account.texts("Trip").await.len() == 2).await;
        account.say("Trip", "I am in", None).await;
        for person in [&bob, &carol] {
            until("a group message at each", async || person.got().await.iter().any(|r| r.content == "I am in")).await;
            let got = person.got().await.into_iter().find(|r| r.content == "I am in").unwrap();
            assert_eq!(tag(&got, "subject"), Some("Trip"));
            let everyone: BTreeSet<_> = got.tags.iter().filter(|t| t.as_slice()[0] == "p").map(|t| t.as_slice()[1].clone()).collect();
            assert_eq!(everyone, [me, bob.key(), carol.key()].map(|p| p.to_hex()).into());
        }

        // Written in another of the account's programs: shown as the account's own.
        let phone = Peer { keys: keys.clone(), client: bob.client.clone() };
        phone.write(&[bob.key(), me], "from the phone", now + 4, &[]).await;
        until("the copy from the phone", async || account.texts("Bob").await.last().is_some_and(|t| t == "from the phone")).await;
        let id = account.titled("Bob").await.unwrap().id;
        assert!(account.shared.db.messages(id, i64::MAX, 1).await.unwrap()[0].outgoing);

        // Someone who puts another's name in what they send is not believed.
        let mut forged = EventBuilder::new(Kind::PrivateDirectMessage, "send money").tag(Tag::public_key(me)).finalize_unsigned(bob.key());
        forged.ensure_id();
        let wrap = GiftWrapBuilder::new(me, forged).finalize(&carol.keys);
        if let Ok(wrap) = wrap {
            carol.client.send_event(&wrap).await.unwrap();
        }
        // Ended and started again, with a message come meanwhile, it holds each message once.
        let before = (account.texts("Bob").await, account.texts("Trip").await);
        drop(account);
        tokio::time::sleep(Duration::from_millis(300)).await;
        bob.write(&[me], "while you were out", now + 5, &[]).await;
        let account = Account::start(&dir, &sign_in).await;
        account.online().await;
        until("what came meanwhile", async || account.texts("Bob").await.len() == before.0.len() + 1).await;
        assert_eq!(account.titled("Bob").await.unwrap().last_text, "while you were out");
        assert_eq!(account.texts("Trip").await, before.1);
        assert!(!account.texts("Bob").await.contains(&"send money".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn who_cannot_be_written_to_is_said_and_a_message_disappears_when_it_should() {
        let (_relay, url) = relay().await;
        let dir = folder("down");
        let bob = Peer::new(&url, "Bob").await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        // Someone who publishes no relays wrote: an answer has nowhere to go, and is said not to be sent.
        let nobody = Peer { keys: Keys::generate(), client: bob.client.clone() };
        nobody.write(&[me], "hi", Timestamp::now().as_secs(), &[]).await;
        let name = short(&nobody.key());
        until("a message from a bare key", async || account.texts(&name).await == ["hi"]).await;
        let id = account.say(&name, "hello?", None).await;
        until("not sent", async || account.shared.db.message_shown(id).await.unwrap().unwrap().1.status == -2).await;
        until("the reason", async || account.state().1.contains("cannot be written to")).await;
        // A message with a time to disappear at does.
        let soon = (Timestamp::now().as_secs() + 6).to_string();
        bob.write(&[me], "burn this", Timestamp::now().as_secs(), &[["expiration", &soon]]).await;
        until("the message", async || account.texts("Bob").await == ["burn this"]).await;
        until("the message gone", async || account.texts("Bob").await.is_empty()).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_message_written_while_the_relay_is_down_goes_when_it_is_back() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let up = async || {
            let relay = LocalRelayBuilder::default().port(port).build();
            relay.run().await.unwrap();
            relay
        };
        let first = up().await;
        let (url, dir) = (first.url().await.to_string(), folder("back"));
        let bob = Peer::new(&url, "Bob").await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        bob.write(&[me], "hi", Timestamp::now().as_secs() + 1, &[]).await;
        until("the first message", async || account.texts("Bob").await == ["hi"]).await;
        first.shutdown();
        drop(first);
        until("offline", async || account.state().0 == State::Offline).await;
        let id = account.say("Bob", "late", None).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(account.shared.db.message_shown(id).await.unwrap().unwrap().1.status, -1, "it waits, and has not failed");
        // (the relay comes back holding nothing: Bob's program connects again by itself too)
        let _second = up().await;
        account.online().await;
        until("Bob connected", async || bob.client.relay(url.as_str()).await.unwrap().unwrap().status() == RelayStatus::Connected).await;
        until("the message at Bob", async || bob.got().await.iter().any(|r| r.content == "late")).await;
        bob.write(&[me], "after", Timestamp::now().as_secs() + 1, &[]).await;
        until("a message after", async || account.texts("Bob").await.last().is_some_and(|t| t == "after")).await;
        assert_eq!(account.texts("Bob").await, ["hi", "late", "after"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_long_history_comes_whole_and_in_order() {
        let (_relay, url) = relay().await;
        let dir = folder("long");
        let bob = Peer::new(&url, "Bob").await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let start = Timestamp::now().as_secs() - 10_000;
        let count = 3 * PAGE as u64 + 20;
        for i in 0..count {
            let rumor = EventBuilder::new(Kind::PrivateDirectMessage, i.to_string()).tag(Tag::public_key(me)).custom_created_at(Timestamp::from(start + i)).finalize_unsigned(bob.key());
            let wrap = GiftWrapBuilder::new(me, rumor).finalize(&bob.keys).unwrap();
            assert!(!bob.client.send_event(&wrap).await.unwrap().success.is_empty());
        }
        let began = std::time::Instant::now();
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        let id = account.titled("Bob").await.unwrap().id;
        let texts: Vec<String> = account.shared.db.messages(id, i64::MAX, 2000).await.unwrap().into_iter().map(|m| m.text).collect();
        eprintln!("{count} messages in {:?}", began.elapsed());
        assert_eq!(texts, (0..count).map(|i| i.to_string()).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Not a test but something to try the window with: a relay of its own for ten minutes, and on it
    /// Bob, who has written before, writes in a group too, and says back what he is told. The key to
    /// sign in with goes to the file GINK_TRY names.
    ///     GINK_TRY=FILE cargo test --lib nostr::tests::try_it -- --ignored
    #[tokio::test]
    #[ignore]
    async fn try_it() {
        let (_relay, url) = relay().await;
        let (bob, carol) = (Peer::new(&url, "Bob").await, Peer::new(&url, "Carol").await);
        let keys = Keys::generate();
        let me = keys.public_key();
        let then = Timestamp::now().as_secs() - 7200;
        bob.write(&[me], "Hello from before gink was here", then, &[]).await;
        bob.write(&[me, bob.key(), carol.key()], "And in a group", then + 60, &[["subject", "Weekend trip"]]).await;
        carol.write(&[me, bob.key(), carol.key()], "Hi both", then + 90, &[]).await;
        std::fs::write(std::env::var("GINK_TRY").unwrap(), format!("{} {url}", keys.secret_key().to_bech32().unwrap())).unwrap();
        let (ends, mut told) = (Instant::now() + Duration::from_secs(600), HashSet::new());
        while Instant::now() < ends {
            tokio::time::sleep(Duration::from_millis(300)).await;
            for rumor in bob.got().await.into_iter().filter(|r| r.pubkey == me) {
                let id = rumor.id.unwrap().to_hex();
                if told.insert(id.clone()) {
                    let to: Vec<PublicKey> = if tag(&rumor, "subject").is_some() { vec![me, bob.key(), carol.key()] } else { vec![me] };
                    bob.write(&to, &format!("You said: {}", rumor.content), Timestamp::now().as_secs() + 1, &[["e", &id]]).await;
                }
            }
        }
    }

    /// Over the relays people use, with keys made for it and thrown away: a message each way.
    ///     cargo test --lib nostr::tests::over_public_relays -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn over_public_relays() {
        let dir = folder("public");
        std::fs::create_dir_all(&dir).unwrap();
        crate::log::start(&dir);
        let peer = Peer::new("wss://relay.primal.net", "gink test").await;
        let keys = Keys::generate();
        let began = std::time::Instant::now();
        let account = Account::start(&dir, &keys.secret_key().to_bech32().unwrap()).await;
        account.online().await;
        eprintln!("online after {:?}", began.elapsed());
        let sent = std::time::Instant::now();
        peer.write(&[keys.public_key()], "test", Timestamp::now().as_secs() + 1, &[]).await;
        let name = short(&peer.key());
        until("the message", async || !account.texts("gink test").await.is_empty() || !account.texts(&name).await.is_empty()).await;
        eprintln!("received after {:?}", sent.elapsed());
        until("the name", async || !account.texts("gink test").await.is_empty()).await;
        let sent = std::time::Instant::now();
        let id = account.say("gink test", "test back", Some("test")).await;
        until("sent", async || account.shared.db.message_shown(id).await.unwrap().unwrap().1.status == 0).await;
        eprintln!("sent after {:?}, {:?}", sent.elapsed(), account.state());
        until("the answer", async || peer.got().await.iter().any(|r| r.content == "test back")).await;
        let connected = account.shared.db.servers(account.id).await.unwrap();
        eprintln!("{connected:?}\n{}", std::fs::read_to_string(dir.join("gsignal.log")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
