//! A Nostr account: private messages with one person and in groups, as NIP-17 has them, which other
//! Nostr programs such as 0xchat show too. The account is its secret key, and signing in is giving
//! that key, "nsec1..." or 64 hex digits. (Relays given after the key, with spaces between, are asked
//! in place of LOOKUP and INBOX, for a relay of one's own, and http addresses are used in place of
//! the usual file servers.)
//!
//! A message travels as an event nobody signs (the rumor), sealed by its sender and wrapped for each
//! receiver apart under a key used once, so a relay sees only whom a wrap is for. It is put on the
//! relays its receiver publishes for that (a kind 10050 list), and one copy goes to the sender's own,
//! which is how the account's other programs show what was sent here. A group is nothing but the set
//! of people a message is for: with one person more or fewer it is another group.
//!
//! What a relay holds is asked for at each connection, from LOOKBACK before it last gave everything,
//! since a wrap's time is up to two days earlier than its sending. Nothing is published but messages,
//! with their reactions and files, whom the user blocks (nostr_blocks.rs), and what they report: the
//! account's profile and relay lists are left as its other programs have them.
//!
//! Files and people's pictures are fetched from wherever their senders keep them, which tells that
//! server the user's address: so only in conversations the user has accepted, or when asked.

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

use crate::db::{Db, NewAttachment, NewMessage, Waiting};
use crate::nostr_blocks::{self, List};
use crate::nostr_files::{self, Missing, Pointer};
use crate::shared::{now_ms, Command, Event, Shared, State};
use crate::signal::image_size;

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
/// How long until someone is looked up again who had no name yet when they write, or could not be reached.
const SOON: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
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
const REACTION_MAX: usize = 32;
const LIVE: &str = "gink-inbox";
const FILE: u16 = 15;
/// The largest file fetched as its message arrives, and the largest fetched when the user asks.
const UNASKED_MAX: i64 = if cfg!(test) { 1 << 20 } else { crate::signal::FETCH_MAX };
const ASKED_MAX: i64 = 200 << 20;
/// The largest picture of a person that is kept.
const PICTURE_MAX: i64 = 4 << 20;
/// How many files or pictures are fetched at once.
const FETCHES: usize = 3;
/// How long after a file could not be fetched it is tried again.
const FETCH_AGAIN: Duration = Duration::from_secs(60);

/// What the account's key and relays are, from what was typed.
#[derive(Clone)]
struct SignIn {
    keys: Keys,
    lookup: Vec<RelayUrl>,
    inbox: Vec<RelayUrl>,
    /// The servers files are left on.
    servers: Vec<String>,
}

fn parse_sign_in(typed: &str) -> Result<SignIn, String> {
    let mut words = typed.split_whitespace();
    // (what is wrong with it is not told by the library's own words, which could repeat the key)
    let keys = words.next().and_then(|key| Keys::parse(key).ok()).ok_or("that is not a Nostr secret key, which starts with nsec1")?;
    let (servers, words): (Vec<&str>, Vec<&str>) = words.partition(|word| word.starts_with("http"));
    let servers = if servers.is_empty() { nostr_files::SERVERS } else { &servers[..] }.iter().map(|url| url.trim_end_matches('/').to_owned()).collect();
    let own = words.into_iter().map(|url| RelayUrl::parse(url).map_err(|_| format!("{url} is not a relay's address"))).collect::<Result<Vec<_>, _>>()?;
    let usual = |urls: &[&str]| urls.iter().filter_map(|url| RelayUrl::parse(url).ok()).collect::<Vec<_>>();
    Ok(if own.is_empty() { SignIn { keys, lookup: usual(LOOKUP), inbox: usual(INBOX), servers } } else { SignIn { keys, lookup: own.clone(), inbox: own, servers } })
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
    /// Whether something was missing: they publish no name, or a message did not reach them.
    wanting: bool,
    /// Where their picture is, "" when their profile names none; None when no profile was found.
    picture: Option<String>,
}

/// What is sent: a waiting message, or a waiting change to one, by its id.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Sending {
    Message(i64),
    Change(i64),
}

/// Something on its way: kept so that a second try is the same message, and goes only where the
/// first did not reach.
struct Underway {
    rumors: Vec<UnsignedEvent>,
    left: Vec<PublicKey>,
    reached: usize,
    /// Which relays took which rumor's copy for whom: they are not given it again.
    took: HashSet<(Option<EventId>, PublicKey, RelayUrl)>,
}

/// Something that failed, and is left alone until a time that is further off after each failure.
struct Later {
    until: Instant,
    times: u32,
    error: String,
}

impl Later {
    fn after(before: Option<&Self>, error: String) -> Self {
        let times = before.map_or(0, |b| b.times) + 1;
        Self { until: Instant::now() + STALE.min(RETRY * (1 << (times - 1).min(10))), times, error }
    }
}

/// Whether a relay refused because it was given too much, and not for what it was given.
fn wants_less(error: &str) -> bool {
    let error = error.to_lowercase();
    error.starts_with("rate-limited:") || ["banned", "rate-limit", "rate limit", "too many"].iter().any(|said| error.contains(said))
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
    underway: RefCell<HashMap<Sending, Underway>>,
    /// What failed to be sent and is to be tried again.
    later: RefCell<HashMap<Sending, Later>>,
    /// Relays that said they are given too much.
    resting: RefCell<HashMap<RelayUrl, Later>>,
    /// The wraps opened already, which several relays hold and give again.
    opened: RefCell<HashSet<EventId>>,
    /// Told when messages wait to be sent.
    flush: Notify,
    /// Told when someone was met whose name is not known.
    names: Notify,
    /// Told when files, or people's pictures, may wait to be fetched.
    files: Notify,
    pictures: Notify,
    blocks: Notify,
    /// The account's block list as published, once a relay has given it.
    block_list: RefCell<Option<Signed>>,
    /// How many relays answered the last time someone was looked up.
    answered: Cell<usize>,
    servers: Vec<String>,
    web: reqwest::Client,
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

/// Where a published profile says the person's picture is, "" for nowhere.
fn profile_picture(content: &str) -> String {
    let profile: serde_json::Value = serde_json::from_str(content).unwrap_or_default();
    profile["picture"].as_str().unwrap_or_default().trim().to_owned()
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

/// What a rumor says, as text: "" for a file.
fn words(rumor: &UnsignedEvent) -> Option<String> {
    match rumor.kind {
        Kind::PrivateDirectMessage => Some(rumor.content.clone()).filter(|t| !t.trim().is_empty()),
        kind if kind.as_u16() == FILE => Some(String::new()),
        _ => None,
    }
}

/// The emoji a reaction gives: "+" and "-" are Nostr's own for liking and not. (One that is a
/// picture somewhere, ":name:" with its address, is shown by its name.)
fn emoji(content: &str) -> String {
    match content.trim() {
        "" | "+" => "\u{1F44D}".into(),
        "-" => "\u{1F44E}".into(),
        other => clean(other, REACTION_MAX),
    }
}

/// Notes a person, by the short form of their key until their name is known.
async fn meet(db: &Db, account: i64, person: &PublicKey) -> Result<(), String> {
    let key = person.to_hex();
    if db.person_name(account, &key).await.map_err(text)?.is_empty() {
        db.person(account, &key, &short(person)).await.map_err(text)?;
    }
    Ok(())
}

/// The conversation with these people, made if missing; a group takes the name a newer message
/// gives it. Returns whether it was made or renamed.
async fn conversation(db: &Db, account: i64, me: &PublicKey, others: &BTreeSet<PublicKey>, subject: String, at_ms: i64) -> Result<(i64, bool), String> {
    if others.len() < 2 {
        let title = match others.first() {
            Some(other) => db.person_name(account, &other.to_hex()).await.map_err(text)?,
            None => "Note to Self".into(),
        };
        return db.conversation(account, &others.first().unwrap_or(me).to_hex(), DIRECT, &title).await.map_err(text);
    }
    let key = room_key(me, others);
    if let Some((id, _)) = db.conversation_by_key(account, &key).await.map_err(text)? {
        let newer = !subject.is_empty() && at_ms >= db.newest_ms(id).await.map_err(text)?;
        return db.conversation(account, &key, GROUP, if newer { &subject } else { "" }).await.map_err(text);
    }
    let (id, _) = db.conversation(account, &key, GROUP, &subject).await.map_err(text)?;
    db.set_members(id, &others.iter().chain([me]).map(|p| p.to_hex()).collect::<Vec<_>>()).await.map_err(text)?;
    if subject.is_empty() {
        let title = names_of(db, me, id).await?;
        db.conversation(account, &key, GROUP, &title).await.map_err(text)?;
    }
    Ok((id, true))
}

/// What a group nobody named is called: the names of the others in it.
async fn names_of(db: &Db, me: &PublicKey, conversation: i64) -> Result<String, String> {
    let me = me.to_hex();
    let names: Vec<String> = db.members(conversation).await.map_err(text)?.into_iter().filter(|(key, _)| *key != me).map(|(_, name)| name).collect();
    Ok(clean(&names.join(", "), TITLE_MAX))
}

async fn accept(db: &Db, account: i64, conversation: i64, others: &BTreeSet<PublicKey>) -> Result<bool, String> {
    if let (1, Some(other)) = (others.len(), others.first()) {
        return db.accept_person(account, &other.to_hex()).await.map_err(text);
    }
    db.accept_conversation(conversation).await.map_err(text)
}

/// The conversation of an account with the people whose keys were typed, with spaces or commas
/// between, and those whose keys are in `known`: made if missing, and a group named `title` unless
/// that is "". None when something typed is not a person's key, or nobody is named.
pub async fn start(db: &Db, account: i64, typed: &str, known: &[String], title: &str) -> Option<i64> {
    let me = db.accounts().await.ok()?.into_iter().find(|a| a.id == account && a.protocol == "nostr").and_then(|a| parse_sign_in(&a.device_name).ok())?.keys.public_key();
    let typed = typed.split(|c: char| c.is_whitespace() || c == ',').filter(|word| !word.is_empty());
    let mut people = typed.chain(known.iter().map(String::as_str)).map(PublicKey::parse).collect::<Result<BTreeSet<_>, _>>().ok()?;
    if people.is_empty() {
        return None;
    }
    people.remove(&me);
    for person in &people {
        meet(db, account, person).await.ok()?;
        // (whom the user writes to is not to stay blocked, out of sight)
        if db.is_blocked(account, &person.to_hex()).await.ok()? {
            db.unblock(account, &person.to_hex()).await.ok()?;
        }
    }
    let (id, _) = conversation(db, account, &me, &people, clean(title, TITLE_MAX), i64::MAX).await.ok()?;
    accept(db, account, id, &people).await.ok()?;
    Some(id)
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
        // (an account that uses relays inside a private network may be sent there for files as well)
        let private = sign_in.lookup.iter().any(RelayUrl::is_local_addr);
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
            later: RefCell::default(),
            resting: RefCell::default(),
            opened: RefCell::default(),
            flush: Notify::new(),
            names: Notify::new(),
            files: Notify::new(),
            pictures: Notify::new(),
            blocks: Notify::new(),
            block_list: RefCell::default(),
            answered: Cell::new(0),
            servers: sign_in.servers,
            web: nostr_files::client(private),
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
        meet(&shared.db, account, &me).await?;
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
        tokio::task::spawn_local(self.clone().keep_files());
        tokio::task::spawn_local(self.clone().keep_pictures());
        tokio::task::spawn_local(self.clone().keep_blocks());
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
                    Some(Command::Fetch) => self.files.notify_one(),
                    Some(Command::Blocks) => self.blocks.notify_one(),
                    // (one just started too, with people whose names and relays are not known yet)
                    Some(Command::Accept { .. }) => {
                        self.names.notify_one();
                        self.show_files();
                    },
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
        // (what is done to messages after the messages, of which it may be one)
        let done_to = |rumor: &UnsignedEvent| matches!(rumor.kind, Kind::Reaction | Kind::EventDeletion);
        rumors.sort_by_key(|rumor| (done_to(rumor), rumor.created_at));
        for rumor in rumors {
            if done_to(&rumor) { self.store_reaction(&rumor).await? } else { self.store(&rumor).await? }
        }
        Ok(())
    }

    /// Keeps a reaction, or takes back those a deletion names.
    async fn store_reaction(&self, rumor: &UnsignedEvent) -> Result<(), String> {
        let (db, account) = (&self.shared.db, self.account);
        let Some(id) = rumor.id.map(|id| id.to_hex()) else { return Ok(()) };
        let from = if rumor.pubkey == self.me() { String::new() } else { rumor.pubkey.to_hex() };
        if db.is_blocked(account, &from).await.map_err(text)? {
            return Ok(());
        }
        let mut touched = vec![];
        if rumor.kind == Kind::Reaction {
            let Some(target) = tag(rumor, "e") else { return Ok(()) };
            let Some(target) = db.message_by_remote_id(account, target).await.map_err(text)? else { return Ok(()) };
            // (only someone the message is known to be for has a say about it)
            let Some((_, key, kind)) = db.conversation_key(target.conversation).await.map_err(text)? else { return Ok(()) };
            if !from.is_empty() && !self.others_in(target.conversation, &key, kind).await?.contains(&rumor.pubkey) {
                return Ok(());
            }
            db.add_reaction_event(target.id, &id, &from, &emoji(&rumor.content), rumor.created_at.as_secs() as i64 * 1000).await.map_err(text)?;
            touched.push(target.id);
        } else {
            for tag in rumor.tags.iter() {
                if let [name, reaction, ..] = tag.as_slice() && name == "e" {
                    touched.extend(db.take_reaction_back(account, reaction, &from).await.map_err(text)?);
                }
            }
        }
        for message in touched {
            if let Some(target) = db.message(message).await.map_err(text)? {
                self.shared.push(Event::MessageChanged { account, conversation: target.conversation, message });
            }
        }
        Ok(())
    }

    /// Everybody in a conversation but the account.
    async fn others_in(&self, conversation: i64, key: &str, kind: i64) -> Result<BTreeSet<PublicKey>, String> {
        let mut others: BTreeSet<PublicKey> = if kind == GROUP {
            self.shared.db.members(conversation).await.map_err(text)?.iter().filter_map(|(key, _)| PublicKey::from_hex(key).ok()).collect()
        } else {
            PublicKey::from_hex(key).into_iter().collect()
        };
        others.remove(&self.me());
        Ok(others)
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
        // Someone blocked is not heard, in groups either.
        let whose = if rumor.pubkey == me && others.len() == 1 { others.first().map(|other| other.to_hex()) } else { Some(rumor.pubkey.to_hex()) };
        if db.is_blocked(account, &whose.unwrap_or_default()).await.map_err(text)? {
            return Ok(());
        }
        for person in others.iter().chain([&rumor.pubkey]) {
            meet(db, account, person).await?;
        }
        let (conversation, made) = conversation(db, account, &me, &others, tag(rumor, "subject").map(|s| clean(s, TITLE_MAX)).unwrap_or_default(), sent_ms).await?;
        let (outgoing, from) = (rumor.pubkey == me, rumor.pubkey.to_hex());
        let changed = if outgoing {
            self.accept(conversation, &others).await?
        } else {
            db.hold_if_unasked(conversation, &from).await.map_err(text)?
        };
        // A stranger who repeats what a blocked person wrote is blocked too, without a word: the
        // message is kept, for the list of those blocked.
        let spam = !outgoing && !db.accepted(conversation).await.map_err(text)? && nostr_blocks::is_spam(db, account, &from, &words).await.map_err(text)?;
        if (made || changed) && !spam {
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
            if rumor.kind.as_u16() == FILE {
                self.store_file(message, rumor).await?;
            }
            if let Some(at) = expires_ms {
                db.set_expires(message, at).await.map_err(text)?;
            }
            if spam {
                db.block(account, &from, true).await.map_err(text)?;
                self.blocks.notify_one();
                self.names.notify_one();
                return Ok(());
            }
            self.shared.push(Event::Message { account, conversation, message });
            break;
        }
        // (only now, as who is asked about are those the account has conversations with)
        if others.iter().any(|person| self.is_due(person)) {
            self.names.notify_one();
        }
        Ok(())
    }

    /// Notes the file a message is, to be fetched.
    async fn store_file(&self, message: i64, rumor: &UnsignedEvent) -> Result<(), String> {
        let said = |name: &str| tag(rumor, name).unwrap_or_default();
        let pointer = Pointer { url: rumor.content.trim().to_owned(), key: said("decryption-key").to_owned(), nonce: said("decryption-nonce").to_owned(), kept: String::new(), whole: String::new() };
        let side = |n: Option<&str>| n.and_then(|n| n.parse::<i64>().ok()).filter(|n| (1..100_000).contains(n)).unwrap_or(0);
        let mut sides = said("dim").split('x');
        let (width, height) = (side(sides.next()), side(sides.next()));
        let (content_type, name) = (clean(&said("file-type").to_ascii_lowercase(), 100), clean(&said("name").replace(['/', '\\'], "_"), 150));
        let new = NewAttachment {
            message,
            content_type: if content_type.is_empty() { "application/octet-stream" } else { &content_type },
            file_name: &name,
            size: said("size").parse::<i64>().unwrap_or(0).max(0),
            width,
            height,
            voice: false,
            looped: false,
            pointer: Some(&pointer.to_bytes()),
            bytes: None,
        };
        self.shared.db.add_attachment(&new).await.map_err(text)?;
        self.files.notify_one();
        Ok(())
    }

    /// The account's owner has written in a conversation, so it is no request.
    async fn accept(&self, conversation: i64, others: &BTreeSet<PublicKey>) -> Result<bool, String> {
        let changed = accept(&self.shared.db, self.account, conversation, others).await?;
        if changed {
            self.show_files();
        }
        Ok(changed)
    }

    /// Has the files and pictures fetched that waited for a conversation to be accepted.
    fn show_files(&self) {
        self.files.notify_one();
        self.pictures.notify_one();
    }

    async fn mark_read(&self, conversation: i64) {
        if self.shared.db.mark_read(conversation, now_ms()).await.is_ok_and(|read| !read.is_empty()) {
            self.shared.push(Event::Listed { account: self.account, conversation });
        }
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
        let me = self.me();
        // (the account's own block list with its own profile; what others publish of theirs is not looked at)
        let kinds = [Kind::Metadata, Kind::RelayList, Kind::InboxRelays, Kind::MuteList];
        let wanted = Filter::new().kinds(kinds.into_iter().filter(|kind| *kind != Kind::MuteList || people.contains(&me))).authors(people.iter().copied());
        let mut answers: futures::stream::FuturesUnordered<_> = relays.iter().map(|url| {
            let wanted = wanted.clone();
            async move {
                let Ok(Some(relay)) = self.client.relay(url).await else { return Err("not a relay in use".to_owned()) };
                relay.wait_for_connection(ANSWER).await;
                let (events, end) = stored(&relay, wanted).await;
                end.map(|()| events)
            }
        }).collect();
        let (mut newest, mut answered, mut until) = (HashMap::<(PublicKey, Kind), Signed>::new(), 0, Instant::now() + 2 * ANSWER);
        while let Ok(Some(answer)) = tokio::time::timeout_at(until, answers.next()).await {
            let Ok(events) = answer else { continue };
            answered += 1;
            if answered == 1 {
                until = Instant::now() + REST;
            }
            for event in events.into_iter().filter(|e| people.contains(&e.pubkey)) {
                let held = newest.entry((event.pubkey, event.kind)).or_insert_with(|| event.clone());
                if event.created_at > held.created_at {
                    *held = event;
                }
            }
        }
        self.answered.set(answered);
        if answered == 0 {
            return Err("no Nostr relay answered".into());
        }
        if let Some(list) = newest.remove(&(me, Kind::MuteList))
            && let Err(error) = self.take_blocks(list).await
        {
            crate::log::line(&format!("nostr: the account's block list was not read: {error}"));
        }
        let private = self.lookup.iter().any(RelayUrl::is_local_addr);
        let mut names = vec![];
        for person in people {
            let list = |kind| newest.get(&(person, kind)).map(|list| listed(list, private)).filter(|relays| !relays.is_empty());
            // (what a relay does not tell now does not undo what was told before)
            let relays = list(Kind::InboxRelays).or_else(|| list(Kind::RelayList)).unwrap_or_else(|| self.relays_of(&person));
            let profile = newest.get(&(person, Kind::Metadata));
            let picture = profile.map(|p| profile_picture(&p.content)).or_else(|| self.people.borrow().get(&person)?.picture.clone());
            let name = profile.and_then(|profile| profile_name(&profile.content));
            if relays != self.relays_of(&person) {
                self.try_now(&person);
            }
            self.people.borrow_mut().insert(person, Person { relays, asked: Instant::now(), wanting: name.is_none(), picture });
            if let Some(name) = name {
                names.push((person.to_hex(), name));
            }
        }
        self.pictures.notify_one();
        self.rename(names).await
    }

    /// Takes the names people give themselves now, and has their conversations called by them.
    async fn rename(&self, names: Vec<(String, String)>) -> Result<(), String> {
        let (db, account, own) = (&self.shared.db, self.account, self.me());
        let me = own.to_hex();
        // (the groups called by their members' names, which change with them)
        let mut unnamed = vec![];
        for (id, key) in db.conversation_keys(account, GROUP).await.map_err(text)? {
            let title = db.conversation_by_key(account, &key).await.map_err(text)?.map(|(_, title)| title);
            if title == Some(names_of(db, &own, id).await?) {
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
                db.rename_conversation(account, &key, &names_of(db, &own, id).await?).await.map_err(text)?;
                self.shared.push(Event::ConversationChanged { account, conversation: id });
            }
            for (id, _) in db.conversation_keys(account, DIRECT).await.map_err(text)? {
                self.shared.push(Event::ConversationChanged { account, conversation: id });
            }
            self.shared.push(Event::Conversations);
        }
        Ok(())
    }

    /// Everybody the account has a conversation with or blocks, itself included.
    async fn everybody(&self) -> Result<BTreeSet<PublicKey>, String> {
        let mut people = BTreeSet::from([self.me()]);
        for (_, key) in self.shared.db.conversation_keys(self.account, DIRECT).await.map_err(text)? {
            people.extend(PublicKey::from_hex(&key));
        }
        for (id, _) in self.shared.db.conversation_keys(self.account, GROUP).await.map_err(text)? {
            people.extend(self.shared.db.members(id).await.map_err(text)?.iter().filter_map(|(key, _)| PublicKey::from_hex(key).ok()));
        }
        people.extend(self.shared.db.blocked(self.account).await.map_err(text)?.iter().filter_map(|person| PublicKey::from_hex(&person.key).ok()));
        Ok(people)
    }

    fn is_due(&self, person: &PublicKey) -> bool {
        self.people.borrow().get(person).is_none_or(|p| p.asked.elapsed() >= if p.wanting { SOON } else { STALE })
    }

    /// Looks up whoever has not been for a while: at once when someone new is met.
    async fn keep_names(self: Rc<Self>, tell: mpsc::UnboundedSender<Told>) {
        loop {
            tokio::select! {
                _ = self.names.notified() => {},
                _ = tokio::time::sleep(STALE) => {},
            }
            let due: Vec<PublicKey> = self.everybody().await.unwrap_or_default().into_iter().filter(|person| self.is_due(person)).collect();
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

    /// Blocks whom a published block list has that was not known yet, and unblocks whom it no longer
    /// has. What the user did here since, and is still to be published, stays as they did it.
    async fn take_blocks(&self, list: Signed) -> Result<(), String> {
        let (db, account, at) = (&self.shared.db, self.account, list.created_at.as_secs() as i64);
        if self.block_list.borrow().as_ref().is_some_and(|held| held.created_at >= list.created_at) {
            return Ok(());
        }
        // (kept even if it cannot be read, so that it is not taken for missing and written over)
        *self.block_list.borrow_mut() = Some(list.clone());
        let mut people = List::open(&self.keys, &list)?.people();
        people.remove(&self.me().to_hex());
        if at <= db.blocks_time(account).await.map_err(text)? {
            return Ok(());
        }
        let known: BTreeSet<String> = db.listed_blocks(account).await.map_err(text)?.into_iter().collect();
        for key in people.difference(&known) {
            let Ok(person) = PublicKey::from_hex(key) else { continue };
            meet(db, account, &person).await?;
            if !db.is_blocked(account, key).await.map_err(text)? {
                nostr_blocks::block(db, account, key).await.map_err(text)?;
            }
            db.set_listed(account, key, true).await.map_err(text)?;
        }
        for key in known.difference(&people) {
            if db.is_blocked(account, key).await.map_err(text)? {
                db.unblock(account, key).await.map_err(text)?;
            }
            db.set_listed(account, key, false).await.map_err(text)?;
        }
        db.set_blocks_time(account, at).await.map_err(text)?;
        self.names.notify_one();
        self.shared.push(Event::Conversations);
        Ok(())
    }

    /// Publishes whom the user blocked, unblocked and reported, now and whenever told, and again a while after a failure.
    async fn keep_blocks(self: Rc<Self>) {
        let mut failures = 0;
        loop {
            // (one does not wait for the other to be taken)
            let (list, reports) = (self.publish_blocks().await, self.publish_reports().await);
            match list.and(reports) {
                Ok(()) => failures = 0,
                Err(error) => {
                    failures += 1;
                    crate::log::line(&format!("nostr: blocks were not published: {error}"));
                },
            }
            let again = if failures == 0 { STALE } else { STALE.min(RETRY * (1 << failures.min(10))) };
            tokio::select! {
                _ = self.blocks.notified() => {},
                _ = tokio::time::sleep(again) => {},
            }
        }
    }

    async fn publish_reports(&self) -> Result<(), String> {
        let (db, account) = (&self.shared.db, self.account);
        for (person, what) in db.reports(account).await.map_err(text)? {
            let report = EventBuilder::new(Kind::Reporting, "").tag(Tag::parse(["p", &person, &what]).map_err(text)?).finalize(&self.keys).map_err(text)?;
            self.publish(&report).await?;
            db.set_report(account, &person, "").await.map_err(text)?;
        }
        Ok(())
    }

    async fn publish_blocks(&self) -> Result<(), String> {
        let (db, account) = (&self.shared.db, self.account);
        if db.unpublished_blocks(account).await.map_err(text)?.is_empty() {
            return Ok(());
        }
        // The list is replaced as a whole, by whichever program changes it, so the newest is asked for
        // first; and one that is not found is taken for missing only on the word of two relays.
        self.look_up(vec![self.me()]).await?;
        let changes = db.unpublished_blocks(account).await.map_err(text)?;
        if changes.is_empty() {
            return Ok(());
        }
        let (held, known) = (self.block_list.borrow().clone(), db.blocks_time(account).await.map_err(text)?);
        let before = held.as_ref().map_or(0, |list| list.created_at.as_secs());
        if (before as i64) < known {
            return Err("the relays did not give the list as it is now".into());
        }
        if held.is_none() && self.answered.get() < self.lookup.len().min(2) {
            return Err("too few relays answered to tell whether there is a list".into());
        }
        let mut list = held.map_or_else(|| Ok(List::default()), |list| List::open(&self.keys, &list))?;
        for (person, blocked) in &changes {
            list.set(person, *blocked);
        }
        let list = list.seal(&self.keys, Timestamp::from(Timestamp::now().as_secs().max(before + 1)))?;
        self.publish(&list).await?;
        for (person, blocked) in &changes {
            db.set_listed(account, person, *blocked).await.map_err(text)?;
        }
        db.set_blocks_time(account, list.created_at.as_secs() as i64).await.map_err(text)?;
        *self.block_list.borrow_mut() = Some(list);
        Ok(())
    }

    /// Puts something of the account's own on the relays such things are looked for on.
    async fn publish(&self, event: &Signed) -> Result<(), String> {
        let up = self.connected(&self.lookup).await;
        if up.is_empty() {
            return Err("no Nostr relay can be reached".into());
        }
        let sent = self.client.send_event(event).to(up.iter().map(|relay| relay.url().clone())).ok_timeout(ANSWER).await.map_err(text)?;
        if sent.success.keys().any(|url| keeps(url)) {
            return Ok(());
        }
        Err(sent.failed.into_iter().map(|(url, error)| format!("{url}: {}", clean(&error, 200))).collect::<Vec<_>>().join("; "))
    }

    /// What failed and is for this person need not wait longer: they have other relays now.
    fn try_now(&self, person: &PublicKey) {
        let underway = self.underway.borrow();
        self.later.borrow_mut().retain(|sending, _| !underway.get(sending).is_some_and(|u| u.left.contains(person)));
        self.flush.notify_one();
    }

    /// Notes when to try again what failed now, and looks for other relays of those it did not reach.
    fn put_off(&self, sending: Sending, error: &str) {
        let mut later = self.later.borrow_mut();
        let next = Later::after(later.get(&sending), error.to_owned());
        later.insert(sending, next);
        self.names.notify_one();
    }

    /// What went wrong with this the last time, when it is not yet to be tried again.
    fn not_yet(&self, sending: Sending) -> Option<String> {
        self.later.borrow().get(&sending).filter(|later| later.until > Instant::now()).map(|later| later.error.clone())
    }

    /// Sends what waits in the database, now and whenever told, and again a while after a failure:
    /// what failed waits for a time of its own, whatever else is sent meanwhile.
    async fn keep_sending(self: Rc<Self>) {
        let mut failures = 0;
        loop {
            match self.send_waiting().await {
                Ok(()) => (failures, _) = (0, self.trouble.replace(String::new())),
                Err(error) => (failures, _) = (failures + 1, self.trouble.replace(error)),
            }
            let again = if failures == 0 { STALE } else { Duration::from_secs(10 << failures.min(5)) };
            let next = self.later.borrow().values().map(|later| later.until.saturating_duration_since(Instant::now()).max(Duration::from_secs(1))).min();
            let again = again.min(next.unwrap_or(STALE));
            tokio::select! {
                _ = self.flush.notified() => {},
                _ = tokio::time::sleep(again) => {},
            }
        }
    }

    async fn send_waiting(&self) -> Result<(), String> {
        let (db, account) = (&self.shared.db, self.account);
        let mut trouble = Ok(());
        let nowhere = |what: &str, missed: Vec<String>| Err(format!("{what} did not go to {}: no relays are published for messages to them", missed.join(", ")));
        let (messages, changes) = (db.waiting(account).await.map_err(text)?, db.changes(account).await.map_err(text)?);
        // (what the user dropped meanwhile is not waited for)
        let wanted: HashSet<Sending> = messages.iter().map(|m| Sending::Message(m.id)).chain(changes.iter().map(|c| Sending::Change(c.0))).collect();
        self.later.borrow_mut().retain(|sending, _| wanted.contains(sending));
        for waiting in messages {
            let (message, conversation) = (waiting.id, waiting.conversation);
            let sending = Sending::Message(message);
            if let Some(error) = self.not_yet(sending) {
                trouble = Err(error);
                continue;
            }
            match self.send_message(&waiting).await {
                Ok(missed) => {
                    self.later.borrow_mut().remove(&sending);
                    db.mark_sent(message, 0, now_ms()).await.map_err(text)?;
                    if !missed.is_empty() {
                        trouble = nowhere("a message", missed);
                    }
                },
                Err(Failed::Offline(error)) => trouble = Err(error),
                Err(Failed::Now(error)) => {
                    crate::log::line(&format!("nostr: a message was not sent: {error}"));
                    self.put_off(sending, &error);
                    if db.send_failed(message, TRIES).await.map_err(text)? {
                        self.later.borrow_mut().remove(&sending);
                    }
                    trouble = Err(error);
                },
                Err(Failed::ForGood(error)) => {
                    db.send_failed(message, 1).await.map_err(text)?;
                    trouble = Err(error);
                },
            }
            self.shared.push(Event::MessageChanged { account, conversation, message });
        }
        for (id, message, what, value) in changes {
            let sending = Sending::Change(id);
            if let Some(error) = self.not_yet(sending) {
                trouble = Err(error);
                continue;
            }
            // (reactions are the one change the window offers here)
            let sent = if what == 0 { self.send_reaction(id, message, &value).await } else { Ok(vec![]) };
            let done = match sent {
                Ok(_) => Some((true, 1)),
                Err(Failed::Offline(error)) => {
                    trouble = Err(error);
                    None
                },
                Err(Failed::Now(error)) => {
                    self.put_off(sending, &error);
                    trouble = Err(error);
                    Some((false, TRIES))
                },
                Err(Failed::ForGood(error)) => {
                    trouble = Err(error);
                    Some((false, 1))
                },
            };
            if let Some((sent, tries)) = done {
                if db.change_done(id, sent, tries).await.map_err(text)? || sent {
                    self.later.borrow_mut().remove(&sending);
                }
            }
            if let Some(target) = db.message(message).await.map_err(text)? {
                self.shared.push(Event::MessageChanged { account, conversation: target.conversation, message });
            }
        }
        trouble
    }

    async fn send_message(&self, waiting: &Waiting) -> Result<Vec<String>, Failed> {
        let sending = Sending::Message(waiting.id);
        if !self.underway.borrow().contains_key(&sending) {
            self.leave_file(waiting.id).await?;
            let begun = self.begin(waiting).await.map_err(Failed::Now)?;
            self.underway.borrow_mut().insert(sending, begun);
        }
        self.send(sending).await
    }

    /// Gives a message the emoji `value` in place of what the account gave it before, or with ""
    /// takes that back; it shows once sent.
    async fn send_reaction(&self, change: i64, message: i64, value: &str) -> Result<Vec<String>, Failed> {
        let (db, sending, now) = (&self.shared.db, Sending::Change(change), |error: sqlx::Error| Failed::Now(text(error)));
        if !self.underway.borrow().contains_key(&sending) {
            let Some(target) = db.message(message).await.map_err(now)? else { return Ok(vec![]) };
            let Some(id) = db.remote_id(message).await.map_err(now)? else { return Ok(vec![]) };
            let Some((_, key, kind)) = db.conversation_key(target.conversation).await.map_err(now)? else { return Ok(vec![]) };
            let (me, author) = (self.me(), PublicKey::from_hex(&target.sender).unwrap_or(self.me()));
            let held = db.own_reaction_events(message).await.map_err(now)?;
            let rumor = |kind: Kind, content: &str, tags: Vec<Vec<&str>>| {
                let tags = tags.into_iter().filter_map(|tag| Tag::parse(tag).ok());
                let mut rumor = EventBuilder::new(kind, content).tags(tags).finalize_unsigned(me);
                rumor.ensure_id();
                rumor
            };
            let mut rumors = vec![];
            if !held.is_empty() {
                rumors.push(rumor(Kind::EventDeletion, "", held.iter().map(|id| vec!["e", id]).chain([vec!["k", "7"]]).collect()));
            }
            if !value.is_empty() {
                let of = if db.attachments(message).await.map_err(now)?.is_empty() { "14" } else { "15" };
                rumors.push(rumor(Kind::Reaction, value, vec![vec!["e", &id], vec!["p", &author.to_hex()], vec!["k", of]]));
            }
            let others = self.others_in(target.conversation, &key, kind).await.map_err(Failed::Now)?;
            let reached = usize::from(others.is_empty());
            self.underway.borrow_mut().insert(sending, Underway { rumors, left: others.into_iter().chain([me]).collect(), reached, took: HashSet::new() });
        }
        let rumors = self.underway.borrow().get(&sending).map(|u| u.rumors.clone()).unwrap_or_default();
        let missed = self.send(sending).await?;
        for rumor in rumors {
            self.store_reaction(&rumor).await.map_err(Failed::Now)?;
        }
        Ok(missed)
    }

    /// Sends what is underway to everybody it is for that it has not reached yet, and a copy to the
    /// account's own relays. Returns the names of those in a group who publish no relays to send it to.
    async fn send(&self, sending: Sending) -> Result<Vec<String>, Failed> {
        let db = &self.shared.db;
        let (rumors, left) = self.underway.borrow().get(&sending).map(|u| (u.rumors.clone(), u.left.clone())).unwrap_or_default();
        let unknown: Vec<PublicKey> = left.iter().filter(|person| self.relays_of(person).is_empty() && **person != self.me()).copied().collect();
        if !unknown.is_empty() {
            self.look_up(unknown).await.map_err(Failed::Offline)?;
        }
        let copies = left.iter().map(|person| {
            let rumors = &rumors;
            async move {
                let mut taken = Ok(true);
                for rumor in rumors {
                    if taken == Ok(true) {
                        taken = self.send_copy(sending, person, rumor.clone()).await;
                    }
                }
                (*person, taken)
            }
        });
        let results: Vec<(PublicKey, Result<bool, String>)> = futures::stream::iter(copies).buffer_unordered(COPIES).collect().await;
        let (mut nowhere, mut failed) = (vec![], None);
        for (person, result) in results {
            match result {
                Ok(true) => {
                    if let Some(u) = self.underway.borrow_mut().get_mut(&sending) {
                        u.left.retain(|p| *p != person);
                        u.reached += usize::from(person != self.me());
                    }
                },
                result => {
                    // (they may publish other relays by the next try)
                    if let Some(p) = self.people.borrow_mut().get_mut(&person) {
                        p.wanting = true;
                    }
                    let name = db.person_name(self.account, &person.to_hex()).await.map_err(|e| Failed::Now(text(e)))?;
                    match result {
                        Err(error) => failed = Some(if person == self.me() { format!("the account's own relays did not take its copy: {error}") } else { format!("{name} was not reached: {error}") }),
                        _ => {
                            self.names.notify_one();
                            nowhere.push(name);
                        },
                    }
                },
            }
        }
        if let Some(error) = failed {
            // (without any connection it is not the message's fault, and does not count against it)
            let any = self.client.relays().all().await.values().any(|relay| relay.status() == RelayStatus::Connected);
            return Err(if any { Failed::Now(error) } else { Failed::Offline("no Nostr relay can be reached".into()) });
        }
        let reached = self.underway.borrow_mut().remove(&sending).map_or(0, |u| u.reached);
        if reached == 0 && !nowhere.is_empty() {
            return Err(Failed::ForGood(format!("{} cannot be written to: no relays are published for messages to them", nowhere.join(", "))));
        }
        Ok(nowhere)
    }

    /// Leaves a waiting message's file, if it has one, on a file server, encrypted. That is done
    /// once, and noted, so that a message tried again is the same one.
    async fn leave_file(&self, message: i64) -> Result<(), Failed> {
        let (db, now) = (&self.shared.db, |error: sqlx::Error| Failed::Now(text(error)));
        if db.left_at(message).await.map_err(now)?.is_some() {
            return Ok(());
        }
        let Some((.., bytes)) = db.files(message).await.map_err(now)?.into_iter().next() else { return Ok(()) };
        let (kept, mut pointer) = nostr_files::encrypt(&bytes).map_err(Failed::Now)?;
        pointer.url = nostr_files::leave(&self.web, &self.servers, &kept).await.map_err(|(said, offline)| {
            let error = format!("no file server took the file: {said}");
            if offline { Failed::Offline(error) } else { Failed::Now(error) }
        })?;
        db.set_left_at(message, &pointer.to_bytes()).await.map_err(now)
    }

    /// Makes a waiting message's rumor, which is the same one again if the program ended before it was sent.
    async fn begin(&self, waiting: &Waiting) -> Result<Underway, String> {
        let (db, me) = (&self.shared.db, self.me());
        let others = self.others_in(waiting.conversation, &waiting.key, waiting.kind).await?;
        let mut tags: Vec<Tag> = others.iter().map(|person| Tag::public_key(*person)).collect();
        if others.len() != 1 {
            // (0xchat knows a group by these tags alone, so the account is in them)
            tags.push(Tag::public_key(me));
        }
        let mut add = |name: &str, value: &str| Tag::parse([name, value]).map(|tag| tags.push(tag)).map_err(text);
        if waiting.quote_sender.is_some()
            && let Some(answered) = db.message_at(self.account, waiting.quote_sender.as_deref().unwrap_or(""), waiting.quote_ms).await.map_err(text)?
            && let Some(id) = db.remote_id(answered.id).await.map_err(text)?
        {
            add("e", &id)?;
        }
        if waiting.kind == GROUP {
            let title = db.conversation_by_key(self.account, &waiting.key).await.map_err(text)?.map(|(_, title)| title).unwrap_or_default();
            if !title.is_empty() && title != names_of(db, &me, waiting.conversation).await? {
                add("subject", &title)?;
            }
        }
        // A message is a text or a file (gsc_send keeps them apart).
        let left = db.left_at(waiting.id).await.map_err(text)?.and_then(|bytes| Pointer::from_bytes(&bytes));
        let (kind, content) = match (left, db.attachments(waiting.id).await.map_err(text)?.first()) {
            (Some(left), Some(file)) => {
                add("file-type", &file.content_type)?;
                add("encryption-algorithm", "aes-gcm")?;
                add("decryption-key", &left.key)?;
                add("decryption-nonce", &left.nonce)?;
                add("x", &left.kept)?;
                add("ox", &left.whole)?;
                add("size", &file.size.to_string())?;
                if file.width > 0 && file.height > 0 {
                    add("dim", &format!("{}x{}", file.width, file.height))?;
                }
                // (not one of NIP-17's: a document would come without its name)
                add("name", &file.file_name)?;
                (Kind::from(FILE), left.url)
            },
            _ => (Kind::PrivateDirectMessage, waiting.text.clone()),
        };
        let mut rumor = EventBuilder::new(kind, content).tags(tags).custom_created_at(Timestamp::from(waiting.sent_ms as u64 / 1000)).finalize_unsigned(me);
        rumor.ensure_id();
        // (noted before it is sent, so that the copy that comes back is known)
        if let Some(id) = rumor.id {
            db.set_remote_id(waiting.id, &id.to_hex()).await.map_err(text)?;
        }
        if self.accept(waiting.conversation, &others).await? {
            self.shared.push(Event::Conversations);
        }
        Ok(Underway { rumors: vec![rumor], left: others.into_iter().chain([me]).collect(), reached: usize::from(waiting.key == me.to_hex()), took: HashSet::new() })
    }

    /// Fetches the files that wait, now and whenever told, and again a while after a failure.
    async fn keep_files(self: Rc<Self>) {
        loop {
            let waiting = self.shared.db.pending_attachments(self.account, UNASKED_MAX, false).await.unwrap_or_default();
            let fetched: Vec<bool> = futures::stream::iter(waiting).map(|(id, conversation, message, pointer)| self.fetch_file(id, conversation, message, pointer)).buffer_unordered(FETCHES).collect().await;
            let again = if fetched.contains(&false) { FETCH_AGAIN } else { STALE };
            tokio::select! {
                _ = self.files.notified() => {},
                _ = tokio::time::sleep(again) => {},
            }
        }
    }

    /// Fetches and opens one file. Returns false when it may come if tried again.
    async fn fetch_file(&self, id: i64, conversation: i64, message: i64, pointer: Vec<u8>) -> bool {
        let (db, account) = (&self.shared.db, self.account);
        let said = db.attachments(message).await.unwrap_or_default().into_iter().find(|a| a.id == id).map_or(0, |a| a.size);
        // (one over UNASKED_MAX is here only because the user asked for it)
        let max = if said > UNASKED_MAX { ASKED_MAX } else { UNASKED_MAX };
        let fetched = match Pointer::from_bytes(&pointer) {
            Some(pointer) => nostr_files::fetch(&self.web, &pointer.url, max).await.and_then(|bytes| nostr_files::decrypt(&pointer, bytes).ok_or(Missing::Refused("it does not open with the key that came with it".into()))),
            None => Err(Missing::Refused("nothing says where it is".into())),
        };
        let (kept, whole) = match fetched {
            Ok(bytes) => {
                // (0xchat calls every picture a PNG)
                if let Some(kind) = nostr_files::picture_type(&bytes) {
                    let _ = db.set_attachment_kind(id, bytes.len() as i64, Some(kind)).await;
                }
                (db.set_attachment_bytes(id, &bytes, image_size(&bytes)).await, true)
            },
            // (it waits to be asked for, now that its size is known)
            Err(Missing::Large(size)) if size > said && max < ASKED_MAX => (db.set_attachment_kind(id, size, None).await, true),
            Err(why) => {
                crate::log::line(&format!("nostr: a file was not fetched: {}", match why {
                    Missing::Large(size) => format!("it is over {} MB", size >> 20),
                    Missing::Refused(why) | Missing::Failed(why) => clean(&why, 200),
                }));
                (db.attachment_failed(id).await, false)
            },
        };
        self.shared.push(Event::MessageChanged { account, conversation, message });
        whole && kept.is_ok()
    }

    /// Fetches the pictures of the people in accepted conversations whose profiles name another
    /// than the one held.
    async fn keep_pictures(self: Rc<Self>) {
        let (db, account) = (&self.shared.db, self.account);
        loop {
            let mut wanted = vec![];
            for key in db.accepted_people(account).await.unwrap_or_default() {
                let Some(url) = PublicKey::from_hex(&key).ok().and_then(|person| self.people.borrow().get(&person)?.picture.clone()) else { continue };
                if db.picture_asked(account, &key).await.ok().flatten().and_then(|held| held.0).unwrap_or_default() != url {
                    wanted.push((key, url));
                }
            }
            let mut fetches = futures::stream::iter(wanted).map(|(key, url)| async {
                let picture = if url.is_empty() { Ok(None) } else { nostr_files::fetch(&self.web, &url, PICTURE_MAX).await.map(|bytes| Some(bytes).filter(|b| nostr_files::picture_type(b).is_some())) };
                (key, url, picture)
            }).buffer_unordered(FETCHES);
            while let Some((key, url, picture)) = fetches.next().await {
                // (one that cannot be had is noted as none, until the profile names another; one that
                // did not come this time is tried again later)
                let picture = match picture {
                    Ok(picture) => picture,
                    Err(Missing::Large(_) | Missing::Refused(_)) => None,
                    Err(Missing::Failed(_)) => continue,
                };
                if db.set_avatar(account, &key, picture.as_deref(), &url, now_ms()).await.unwrap_or(false) {
                    self.shared.push(Event::Conversations);
                }
            }
            drop(fetches);
            tokio::select! {
                _ = self.pictures.notified() => {},
                _ = tokio::time::sleep(STALE) => {},
            }
        }
    }

    /// Puts a person's copy on those of their relays that do not have it and do not rest. Returns
    /// false when they publish none.
    async fn send_copy(&self, sending: Sending, person: &PublicKey, rumor: UnsignedEvent) -> Result<bool, String> {
        let mut relays = if *person == self.me() { self.inbox.borrow().clone() } else { self.relays_of(person) };
        if relays.is_empty() {
            return Ok(false);
        }
        let of = |url: &RelayUrl| (rumor.id, *person, url.clone());
        let took: Vec<RelayUrl> = self.underway.borrow().get(&sending).map_or(vec![], |u| relays.iter().filter(|url| u.took.contains(&of(url))).cloned().collect());
        if took.iter().any(keeps) {
            return Ok(true);
        }
        let lost = |url: &RelayUrl| format!("only {url} took it, which loses private messages");
        let mut rests = None;
        relays.retain(|url| {
            let resting = self.resting.borrow();
            let rest = resting.get(url).filter(|rest| rest.until > Instant::now());
            rests = rests.take().or(rest.map(|rest| format!("{url}: {}", rest.error)));
            rest.is_none() && !took.contains(url)
        });
        if relays.is_empty() {
            return Err(rests.or(took.first().map(lost)).unwrap_or_default());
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
        let keys: Vec<_> = up.iter().map(|relay| of(relay.url())).collect();
        let wrap = GiftWrapBuilder::new(*person, rumor).finalize(&self.keys).map_err(text)?;
        let sent = self.client.send_event(&wrap).to(up.iter().map(|relay| relay.url().clone())).ok_timeout(ANSWER).await.map_err(text)?;
        if let Some(u) = self.underway.borrow_mut().get_mut(&sending) {
            u.took.extend(keys.into_iter().filter(|(.., url)| sent.success.contains_key(url)));
        }
        let mut resting = self.resting.borrow_mut();
        resting.retain(|url, _| !sent.success.contains_key(url));
        for (url, error) in sent.failed.iter().filter(|(_, error)| wants_less(error)) {
            let rest = Later::after(resting.get(url), clean(error, 200));
            crate::log::line(&format!("nostr: {url} is given nothing for {} s: {}", rest.until.saturating_duration_since(Instant::now()).as_secs() + 1, rest.error));
            resting.insert(url.clone(), rest);
        }
        if !sent.success.keys().any(|url| keeps(url)) {
            if let Some(url) = sent.success.keys().next().or(took.first()) {
                return Err(lost(url));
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
    use nostr_sdk::local_relay::{LocalRelay, LocalRelayBuilder, RateLimit, WritePolicy, WritePolicyResult};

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
            self.wrap(to, &rumor).await;
            rumor
        }

        async fn wrap(&self, to: &[PublicKey], rumor: &UnsignedEvent) {
            for person in to {
                let wrap = GiftWrapBuilder::new(*person, rumor.clone()).finalize(&self.keys).unwrap();
                assert!(!self.client.send_event(&wrap).await.unwrap().success.is_empty());
            }
        }

        /// Sends something other than a text: a reaction, a deletion or a file.
        async fn give(&self, to: &[PublicKey], kind: Kind, content: &str, tags: &[[&str; 2]]) -> String {
            let tags = tags.iter().map(|t| Tag::parse(*t).unwrap());
            let mut rumor = EventBuilder::new(kind, content).tags(tags).finalize_unsigned(self.key());
            rumor.ensure_id();
            self.wrap(to, &rumor).await;
            rumor.id.unwrap().to_hex()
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
    async fn reactions_go_both_ways_and_can_be_taken_back() {
        let (_relay, url) = relay().await;
        let dir = folder("react");
        let (bob, carol) = (Peer::new(&url, "Bob").await, Peer::new(&url, "Carol").await);
        let keys = Keys::generate();
        let me = keys.public_key();
        let sign_in = format!("{} {url}", keys.secret_key().to_secret_hex());
        let account = Account::start(&dir, &sign_in).await;
        account.online().await;
        let hello = bob.write(&[me], "hello", Timestamp::now().as_secs(), &[]).await.id.unwrap().to_hex();
        until("the message", async || account.texts("Bob").await == ["hello"]).await;
        let conversation = account.titled("Bob").await.unwrap().id;
        let shown = async |account: &Account| account.shared.db.messages(conversation, i64::MAX, 1).await.unwrap().pop().unwrap();
        let message = shown(&account).await.id;
        let react = async |value: &str| {
            account.shared.db.add_change(message, 0, value).await.unwrap();
            account.commands.send(Command::Flush).ok().unwrap();
        };
        // Someone who is not in the conversation has no say.
        carol.give(&[me], Kind::Reaction, "x", &[["e", &hello]]).await;
        bob.give(&[me], Kind::Reaction, "+", &[["e", &hello], ["k", "14"]]).await;
        until("Bob's like", async || shown(&account).await.reactions == "\u{1F44D}").await;
        // The account's own replaces its earlier one, which is taken back at Bob's.
        react("\u{1F602}").await;
        until("the laugh", async || shown(&account).await.reaction == "\u{1F602}").await;
        react("\u{1F622}").await;
        until("the tear", async || shown(&account).await.reaction == "\u{1F622}").await;
        let got = bob.got().await;
        let given: Vec<_> = got.iter().filter(|r| r.kind == Kind::Reaction).collect();
        assert_eq!(given.iter().map(|r| r.content.as_str()).collect::<BTreeSet<_>>(), ["\u{1F602}", "\u{1F622}"].into());
        assert_eq!((tag(given[0], "e"), tag(given[0], "p"), tag(given[0], "k")), (Some(hello.as_str()), Some(bob.key().to_hex().as_str()), Some("14")));
        let back = got.iter().find(|r| r.kind == Kind::EventDeletion).unwrap();
        assert_eq!(tag(back, "e"), given.iter().find(|r| r.content == "\u{1F602}").unwrap().id.map(|id| id.to_hex()).as_deref());
        react("").await;
        until("it taken back", async || shown(&account).await.reaction.is_empty()).await;
        // Bob changes his mind too; and what the relay gives again at the next start brings nothing back.
        let second = bob.give(&[me], Kind::Reaction, "\u{2764}", &[["e", &hello]]).await;
        until("Bob's heart", async || shown(&account).await.reactions == "\u{2764}").await;
        // (one of Bob's cannot be taken back by Carol)
        carol.give(&[me], Kind::EventDeletion, "", &[["e", &second]]).await;
        bob.give(&[me], Kind::EventDeletion, "", &[["e", &second]]).await;
        until("the heart gone", async || shown(&account).await.reactions == "\u{1F44D}").await;
        assert!(account.shared.db.changes(account.id).await.unwrap().is_empty());
        drop(account);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let account = Account::start(&dir, &sign_in).await;
        account.online().await;
        let message = shown(&account).await;
        assert_eq!((message.reactions.as_str(), message.reaction.as_str()), ("\u{1F44D}", ""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn png(size: usize) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x08\0\0\0\x04".to_vec();
        png.resize(size, 5);
        png
    }

    #[tokio::test]
    async fn files_and_pictures_go_both_ways_and_a_strangers_waits() {
        let ((_relay, url), (files, held)) = (relay().await, nostr_files::tests::server().await);
        let dir = folder("files");
        let bob = Peer::new(&url, "Bob").await;
        let web = nostr_files::client(true);
        let leave = async |bytes: &[u8]| {
            let (kept, mut pointer) = nostr_files::encrypt(bytes).unwrap();
            pointer.url = nostr_files::leave(&web, std::slice::from_ref(&files), &kept).await.unwrap();
            pointer
        };
        let face = nostr_files::leave(&web, std::slice::from_ref(&files), &png(700)).await.unwrap();
        bob.publish(EventBuilder::new(Kind::Metadata, format!("{{\"name\":\"Bob\",\"picture\":\"{face}\"}}")).custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 5))).await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let account = Account::start(&dir, &format!("{} {url} {files}/", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        // Bob sends a picture as 0xchat does. Until he is accepted, nothing is asked of a server he names.
        let sent = leave(&png(50_000)).await;
        bob.give(&[me], Kind::from(FILE), &sent.url, &[["p", &me.to_hex()], ["file-type", "image/png"], ["encryption-algorithm", "aes-gcm"], ["decryption-key", &sent.key], ["decryption-nonce", &sent.nonce]]).await;
        until("the message", async || account.titled("Bob").await.is_some_and(|c| c.last_text == "Attachment")).await;
        let conversation = account.titled("Bob").await.unwrap();
        assert!(conversation.request);
        let db = &account.shared.db;
        let message = db.messages(conversation.id, i64::MAX, 1).await.unwrap()[0].id;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let attachment = db.attachments(message).await.unwrap().remove(0);
        assert_eq!((attachment.state, db.avatar(conversation.id).await.unwrap()), (0, None));
        // (accepted as gsc_accept does it)
        db.accept_person(account.id, &bob.key().to_hex()).await.unwrap();
        account.commands.send(Command::Accept { conversation: conversation.id }).ok().unwrap();
        until("the picture", async || db.attachments(message).await.unwrap()[0].state == 1).await;
        assert_eq!(db.attachment_bytes(attachment.id).await.unwrap(), Some(png(50_000)));
        let attachment = db.attachments(message).await.unwrap().remove(0);
        assert_eq!((attachment.width, attachment.height, attachment.size), (8, 4, 50_000));
        until("Bob's own picture", async || db.avatar(conversation.id).await.unwrap() == Some(png(700))).await;

        // A document from here comes to Bob encrypted, with its name and what opens it.
        let count = held.lock().unwrap().len();
        let waiting = db.enqueue(conversation.id, "", now_ms(), None, "").await.unwrap();
        db.add_attachment(&NewAttachment { message: waiting, content_type: "application/pdf", file_name: "plan.pdf", size: 5, width: 0, height: 0, voice: false, looped: false, pointer: None, bytes: Some(b"plan!") }).await.unwrap();
        account.commands.send(Command::Flush).ok().unwrap();
        let is_file = |r: &UnsignedEvent| r.kind.as_u16() == FILE;
        until("the file at Bob's", async || bob.got().await.iter().any(is_file)).await;
        let got = bob.got().await.into_iter().find(is_file).unwrap();
        let said = |name: &str| tag(&got, name).unwrap_or_default().to_owned();
        assert_eq!([said("file-type"), said("encryption-algorithm"), said("name"), said("size")], ["application/pdf", "aes-gcm", "plan.pdf", "5"]);
        let kept = nostr_files::fetch(&web, &got.content, 1000).await.unwrap();
        assert_ne!(kept, b"plan!");
        let pointer = Pointer { url: got.content.clone(), key: said("decryption-key"), nonce: said("decryption-nonce"), kept: String::new(), whole: String::new() };
        assert_eq!(nostr_files::decrypt(&pointer, kept), Some(b"plan!".to_vec()));
        // The copy that comes back is the same message, and the file was left once.
        until("sent", async || db.message_shown(waiting).await.unwrap().unwrap().1.status == 0).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!((account.texts("Bob").await.len(), held.lock().unwrap().len()), (2, count + 1));

        // One that says it is small and is not waits to be asked for; one whose key is wrong fails.
        let mut wrong = leave(b"something").await;
        wrong.key = "ab".repeat(32);
        for pointer in [leave(&vec![3; UNASKED_MAX as usize + 10]).await, wrong] {
            bob.give(&[me], Kind::from(FILE), &pointer.url, &[["p", &me.to_hex()], ["file-type", "text/plain"], ["size", "9"], ["encryption-algorithm", "aes-gcm"], ["decryption-key", &pointer.key], ["decryption-nonce", &pointer.nonce]]).await;
            let before = account.texts("Bob").await.len();
            until("the next file", async || account.texts("Bob").await.len() >= before.max(3)).await;
        }
        until("both files", async || account.texts("Bob").await.len() == 4).await;
        let ids: Vec<i64> = db.messages(conversation.id, i64::MAX, 2).await.unwrap().iter().map(|m| m.id).collect();
        let mut files = vec![];
        // (a message is stored a moment before its file)
        until("the large one's size", async || {
            files = [db.attachments(ids[0]).await.unwrap(), db.attachments(ids[1]).await.unwrap()].into_iter().flatten().collect::<Vec<_>>();
            files.sort_by_key(|f| -f.size);
            files.len() == 2 && files[0].size > UNASKED_MAX
        }).await;
        assert_eq!((files[0].state, files[1].size), (0, 9));
        db.want_attachment(files[0].id).await.unwrap();
        account.commands.send(Command::Fetch).ok().unwrap();
        until("the large one, asked for", async || db.attachments(ids[0]).await.unwrap()[0].state == 1 || db.attachments(ids[1]).await.unwrap()[0].state == 1).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_conversation_is_started_and_an_account_removed_with_all_it_had() {
        let (_relay, url) = relay().await;
        let dir = folder("start");
        let (bob, carol) = (Peer::new(&url, "Bob").await, Peer::new(&url, "Carol").await);
        let keys = Keys::generate();
        let me = keys.public_key();
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        let db = &account.shared.db;
        let npub = |person: &Peer| person.key().to_bech32().unwrap();
        for wrong in ["", " , ", "npub1nobody", &keys.secret_key().to_bech32().unwrap()] {
            assert_eq!(start(db, account.id, wrong, &[], "").await, None, "{wrong}");
        }
        let with_bob = start(db, account.id, &format!(" nostr:{}\n", npub(&bob)), &[], "").await.unwrap();
        account.commands.send(Command::Accept { conversation: with_bob }).ok().unwrap();
        until("Bob's name", async || account.titled("Bob").await.is_some_and(|c| c.id == with_bob && !c.request)).await;
        account.say("Bob", "hello Bob", None).await;
        until("the message at Bob's", async || bob.got().await.iter().any(|r| r.content == "hello Bob")).await;
        // A group of someone known and someone typed, and the same one again however it is asked for.
        let group = start(db, account.id, &npub(&carol), &[bob.key().to_hex()], "Trip").await.unwrap();
        // (the account itself is counted, and one person is no group)
        let count = async |id: i64| db.conversations().await.unwrap().into_iter().find(|c| c.id == id).unwrap().members;
        assert_eq!((count(group).await, count(with_bob).await), (3, 0));
        assert_eq!(start(db, account.id, &format!("{},{},{}", npub(&bob), npub(&carol), me.to_bech32().unwrap()), &[], "").await, Some(group));
        account.say("Trip", "hello both", None).await;
        for person in [&bob, &carol] {
            until("the group's message", async || person.got().await.iter().any(|r| r.content == "hello both" && tag(r, "subject") == Some("Trip"))).await;
        }
        assert_eq!(start(db, account.id, &me.to_hex(), &[], "").await, db.note_to_self(account.id).await.unwrap());
        // Removed, it leaves nothing, and its thread stays quiet about it.
        db.remove_account(account.id).await.unwrap();
        account.shared.statuses.lock().unwrap().clear();
        assert!(db.accounts().await.unwrap().is_empty() && db.conversations().await.unwrap().is_empty());
        bob.write(&[me], "anyone?", Timestamp::now().as_secs(), &[]).await;
        let shared = account.shared.clone();
        drop(account);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(shared.db.conversations().await.unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The block list an account's other program would find.
    async fn block_list(by: &Peer, keys: &Keys) -> BTreeSet<String> {
        let found = by.client.fetch_events(Filter::new().kind(Kind::MuteList).author(keys.public_key())).await.unwrap();
        found.into_iter().max_by_key(|e| e.created_at).map_or_else(BTreeSet::new, |list| List::open(keys, &list).unwrap().people())
    }

    #[tokio::test]
    async fn someone_blocked_is_not_heard_and_who_repeats_them_is_blocked_too() {
        let (_relay, url) = relay().await;
        let dir = folder("blocks");
        let (bob, spam, again, carol, dave) = (Peer::new(&url, "Bob").await, Peer::new(&url, "Spam").await, Peer::new(&url, "Again").await, Peer::new(&url, "Carol").await, Peer::new(&url, "Dave").await);
        let keys = Keys::generate();
        let me = keys.public_key();
        let hex = |p: &Peer| p.key().to_hex();
        // The phone has blocked Dave already, in the form 0xchat uses, and keeps a word there.
        let theirs = async |people: &[&Peer], at: u64| {
            let private = people.iter().map(|p| vec!["p".to_owned(), hex(p), String::new()]).chain([vec!["word".to_owned(), "casino".into()]]).collect::<Vec<_>>();
            let content = nostr::nips::nip04::encrypt(keys.secret_key(), &me, serde_json::to_string(&private).unwrap()).unwrap();
            let list = EventBuilder::new(Kind::MuteList, content).custom_created_at(Timestamp::from(at)).finalize(&keys).unwrap();
            assert!(!bob.client.send_event(&list).await.unwrap().success.is_empty());
        };
        let now = Timestamp::now().as_secs();
        theirs(&[&dave], now - 100).await;
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        let db = &account.shared.db;
        let titles = async || db.conversations().await.unwrap().into_iter().map(|c| c.title).collect::<BTreeSet<_>>();
        let set = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<BTreeSet<_>>();
        let pitch = "I usually don't message first, but I made an exception for you. Take a look: https://u.to/6TLkIg";
        dave.write(&[me], "blocked on the phone", now, &[]).await;
        bob.write(&[me], "hello, it is Bob", now, &[]).await;
        spam.write(&[me], pitch, now, &[]).await;
        again.write(&[me], &pitch.replace("6TLkIg", "other"), now, &[]).await;
        until("those not blocked", async || titles().await == set(&["Bob", "Spam", "Again"])).await;
        // Blocked, Spam goes, with the one already here who wrote the same.
        nostr_blocks::block(db, account.id, &hex(&spam)).await.unwrap();
        db.set_report(account.id, &hex(&spam), "spam").await.unwrap();
        account.commands.send(Command::Blocks).ok().unwrap();
        assert_eq!(titles().await, set(&["Bob"]));
        until("the published list", async || block_list(&bob, &keys).await == [hex(&dave), hex(&spam), hex(&again)].into()).await;
        until("the report", async || bob.client.fetch_events(Filter::new().kind(Kind::Reporting).author(me)).await.unwrap().iter().any(|e| e.tags.iter().any(|t| t.as_slice() == ["p", hex(&spam).as_str(), "spam"]))).await;
        // Another who writes it is blocked as it comes; what is written after that is not kept.
        carol.write(&[me], &pitch.to_uppercase(), now + 1, &[]).await;
        until("Carol blocked", async || db.is_blocked(account.id, &hex(&carol)).await.unwrap()).await;
        carol.write(&[me, bob.key()], "in a group", now + 2, &[]).await;
        bob.write(&[me], "still here", now + 3, &[]).await;
        until("Bob's next", async || account.texts("Bob").await.len() == 2).await;
        assert_eq!(titles().await, set(&["Bob"]));
        let blocked = async || db.blocked(account.id).await.unwrap();
        until("their names", async || blocked().await.iter().map(|b| (b.name.as_str(), b.by_itself)).collect::<BTreeSet<_>>() == [("Carol", true), ("Again", true), ("Spam", false), ("Dave", false)].into()).await;
        assert!(blocked().await.iter().any(|b| b.name == "Spam" && b.text == pitch));
        until("Carol published", async || block_list(&bob, &keys).await.contains(&hex(&carol))).await;
        // Unblocked, Carol is heard again and may say it; the phone unblocks Dave and the rest, but for Spam.
        db.unblock(account.id, &hex(&carol)).await.unwrap();
        account.commands.send(Command::Blocks).ok().unwrap();
        until("Carol taken out", async || !block_list(&bob, &keys).await.contains(&hex(&carol))).await;
        carol.write(&[me], pitch, now + 4, &[]).await;
        until("Carol heard", async || account.texts("Carol").await.len() == 2).await;
        theirs(&[&spam], now + 1000).await;
        // (it is asked for again before the next change is published)
        nostr_blocks::block(db, account.id, &hex(&bob)).await.unwrap();
        account.commands.send(Command::Blocks).ok().unwrap();
        until("both sides' changes", async || block_list(&carol, &keys).await == [hex(&spam), hex(&bob)].into()).await;
        until("Dave unblocked", async || db.blocked(account.id).await.unwrap().len() == 2).await;
        dave.write(&[me], "heard now", now + 5, &[]).await;
        // Whom the user writes to is not blocked any more, and their conversation is shown.
        start(db, account.id, &hex(&bob), &[], "").await.unwrap();
        assert!(!db.is_blocked(account.id, &hex(&bob)).await.unwrap() && titles().await.contains("Bob"));
        until("Dave heard", async || account.texts("Dave").await.last().is_some_and(|t| t == "heard now")).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_name_and_relays_published_later_are_found_when_needed() {
        let (_relay, url) = relay().await;
        let dir = folder("later");
        let bob = Peer::new(&url, "").await;
        // (one that nobody answers at)
        bob.publish(EventBuilder::new(Kind::InboxRelays, "").tag(Tag::parse(["relay", "ws://127.0.0.1:9"]).unwrap()).custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 5))).await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        bob.write(&[me], "who am I?", Timestamp::now().as_secs(), &[]).await;
        let npub = short(&bob.key());
        until("the first message", async || account.texts(&npub).await == ["who am I?"]).await;
        tokio::time::sleep(SOON * 2).await;
        bob.publish(EventBuilder::new(Kind::Metadata, r#"{"name":"Bob"}"#).custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 5))).await;
        bob.write(&[me], "and now?", Timestamp::now().as_secs() + 1, &[]).await;
        until("Bob's name", async || account.titled("Bob").await.is_some()).await;
        let id = account.say("Bob", "hello Bob", None).await;
        tokio::time::sleep(SOON * 2).await;
        bob.publish(EventBuilder::new(Kind::InboxRelays, "").tag(Tag::parse(["relay", &url]).unwrap()).custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 10))).await;
        until("the failure", async || !account.state().1.is_empty()).await;
        // (it is sent there once found, without waiting for the next try)
        until("the message at Bob's", async || bob.got().await.iter().any(|r| r.content == "hello Bob")).await;
        until("sent", async || account.shared.db.message_shown(id).await.unwrap().unwrap().1.status == 0).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn messages_come_from_a_relay_that_gives_them_only_to_whom_they_are_for() {
        let relay = LocalRelayBuilder::default().auth_dm(true).build();
        relay.run().await.unwrap();
        let (url, dir) = (relay.url().await.to_string(), folder("sign-in"));
        let bob = Peer::new(&url, "Bob").await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let at_s = Timestamp::now().as_secs();
        bob.write(&[me], "written before", at_s - 60, &[]).await;
        // (somebody not signed in is refused, so the relay does ask for it)
        assert!(bob.client.fetch_events(Filter::new().kind(Kind::GiftWrap).pubkey(me)).await.is_ok_and(|got| got.is_empty()));
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        until("what was there already", async || account.texts("Bob").await == ["written before"]).await;
        bob.write(&[me], "written after", at_s, &[]).await;
        until("what came while connected", async || account.texts("Bob").await == ["written before", "written after"]).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Refuses every message as a relay does that was given too many, and counts them.
    #[derive(Debug, Clone, Default)]
    struct Full(Arc<std::sync::atomic::AtomicUsize>);

    impl WritePolicy for Full {
        fn admit_event<'a>(&'a self, _: &'a Signed, _: &'a std::net::SocketAddr) -> std::pin::Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Box::pin(async { WritePolicyResult::Reject { prefix: nostr::message::MachineReadablePrefix::RateLimited, message: "you are noting too much".into(), status: false } })
        }
    }

    #[tokio::test]
    async fn a_relay_that_was_given_too_much_is_left_alone() {
        assert!(wants_less("rate-limited: you are noting too much") && wants_less("banned: too many rate-limit violations, try again later"));
        assert!(!wants_less("blocked: not on the list") && !wants_less("auth-required: sign in first"));
        let (_relay, url) = relay().await;
        let (full, dir) = (Full::default(), folder("full"));
        let refusing = LocalRelayBuilder::default().write_policy(full.clone()).build();
        refusing.run().await.unwrap();
        let reads_at = |url: &str, later_s: u64| EventBuilder::new(Kind::InboxRelays, "").tag(Tag::parse(["relay", url]).unwrap()).custom_created_at(Timestamp::from(Timestamp::now().as_secs() + later_s));
        let bob = Peer::new(&url, "Bob").await;
        bob.publish(reads_at(refusing.url().await.as_str(), 5)).await;
        let keys = Keys::generate();
        let account = Account::start(&dir, &format!("{} {url}", keys.secret_key().to_secret_hex())).await;
        account.online().await;
        bob.write(&[keys.public_key()], "write to me", Timestamp::now().as_secs(), &[]).await;
        until("Bob's message", async || account.texts("Bob").await == ["write to me"]).await;
        for text in ["one", "two", "three"] {
            account.say("Bob", text, None).await;
            until("the refusal", async || account.state().1.contains("noting too much")).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        assert_eq!(full.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        // Once Bob reads elsewhere too, all of it goes there, and nothing more to the one that refused.
        bob.publish(reads_at(&url, 10)).await;
        tokio::time::sleep(SOON).await;
        account.say("Bob", "four", None).await;
        until("all at Bob's", async || bob.got().await.len() == 4).await;
        until("no trouble left", async || account.state().1.is_empty()).await;
        assert_eq!(full.0.load(std::sync::atomic::Ordering::Relaxed), 1);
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
    /// Bob, who has written before, sent a picture, writes in a group too, and says back what he is
    /// told and reacts to it. The key to sign in with goes to the file GINK_TRY names, and Dave's
    /// public key, whom nobody has written to, to the same with ".npub". GINK_TRY_PNG is the picture.
    ///     GINK_TRY=FILE GINK_TRY_PNG=FILE cargo test --lib nostr::tests::try_it -- --ignored
    #[tokio::test]
    #[ignore]
    async fn try_it() {
        let (_relay, url) = relay().await;
        let (bob, carol, dave) = (Peer::new(&url, "Bob").await, Peer::new(&url, "Carol").await, Peer::new(&url, "Dave").await);
        let ((files, _), web) = (nostr_files::tests::server().await, nostr_files::client(true));
        let picture = std::fs::read(std::env::var("GINK_TRY_PNG").unwrap()).unwrap();
        let face = nostr_files::leave(&web, std::slice::from_ref(&files), &picture).await.unwrap();
        bob.publish(EventBuilder::new(Kind::Metadata, format!("{{\"name\":\"Bob\",\"picture\":\"{face}\"}}")).custom_created_at(Timestamp::from(Timestamp::now().as_secs() + 1))).await;
        let keys = Keys::generate();
        let me = keys.public_key();
        let then = Timestamp::now().as_secs() - 7200;
        bob.write(&[me], "Hello from before gink was here", then, &[]).await;
        bob.write(&[me, bob.key(), carol.key()], "And in a group", then + 60, &[["subject", "Weekend trip"]]).await;
        carol.write(&[me, bob.key(), carol.key()], "Hi both", then + 90, &[]).await;
        let (kept, sent) = nostr_files::encrypt(&picture).unwrap();
        let at = nostr_files::leave(&web, std::slice::from_ref(&files), &kept).await.unwrap();
        bob.give(&[me], Kind::from(FILE), &at, &[["p", &me.to_hex()], ["file-type", "image/png"], ["encryption-algorithm", "aes-gcm"], ["decryption-key", &sent.key], ["decryption-nonce", &sent.nonce]]).await;
        // (two strangers write the same, and a third once somebody is blocked)
        let pitch = "I usually don't message first, but I made an exception for you. Take a look: https://example.com/6TLkIg";
        let (one, two, three) = (Peer::new(&url, "Ilya").await, Peer::new(&url, "Olga").await, Peer::new(&url, "Vera").await);
        one.write(&[me], pitch, then + 120, &[]).await;
        two.write(&[me], pitch, then + 130, &[]).await;
        let mut third = false;
        let file = std::env::var("GINK_TRY").unwrap();
        std::fs::write(format!("{file}.npub"), dave.key().to_bech32().unwrap()).unwrap();
        std::fs::write(file, format!("{} {url} {files}", keys.secret_key().to_bech32().unwrap())).unwrap();
        let (ends, mut told) = (Instant::now() + Duration::from_secs(600), HashSet::new());
        while Instant::now() < ends {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if !third && !block_list(&bob, &keys).await.is_empty() {
                three.write(&[me], pitch, Timestamp::now().as_secs(), &[]).await;
                third = true;
            }
            for rumor in bob.got().await.into_iter().filter(|r| r.pubkey == me && words(r).is_some()) {
                let id = rumor.id.unwrap().to_hex();
                if told.insert(id.clone()) {
                    let to: Vec<PublicKey> = if tag(&rumor, "subject").is_some() { vec![me, bob.key(), carol.key()] } else { vec![me] };
                    bob.give(&to, Kind::Reaction, "+", &[["e", &id]]).await;
                    bob.write(&to, &format!("You said: {}", rumor.content), Timestamp::now().as_secs() + 1, &[["e", &id]]).await;
                }
            }
        }
    }

    /// Over the relays and file servers people use, with keys made for it and thrown away: a message
    /// each way, a file and a reaction.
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
        // A file left on the public servers, and a reaction taken by the relays.
        let db = &account.shared.db;
        let (conversation, began) = (account.titled("gink test").await.unwrap().id, std::time::Instant::now());
        let file = png(300_000);
        let id = db.enqueue(conversation, "", now_ms(), None, "").await.unwrap();
        db.add_attachment(&NewAttachment { message: id, content_type: "image/png", file_name: "test.png", size: file.len() as i64, width: 8, height: 4, voice: false, looped: false, pointer: None, bytes: Some(&file) }).await.unwrap();
        let first = db.messages(conversation, i64::MAX, 100).await.unwrap()[0].id;
        db.add_change(first, 0, "\u{1F602}").await.unwrap();
        account.commands.send(Command::Flush).ok().unwrap();
        until("the file and the reaction", async || peer.got().await.iter().filter(|r| r.kind == Kind::Reaction || r.kind.as_u16() == FILE).count() == 2).await;
        eprintln!("file and reaction after {:?}", began.elapsed());
        let got = peer.got().await.into_iter().find(|r| r.kind.as_u16() == FILE).unwrap();
        let said = |name: &str| tag(&got, name).unwrap_or_default().to_owned();
        let pointer = Pointer { url: got.content.clone(), key: said("decryption-key"), nonce: said("decryption-nonce"), kept: String::new(), whole: String::new() };
        let bytes = nostr_files::fetch(&nostr_files::client(false), &pointer.url, 1 << 20).await.unwrap();
        assert_eq!(nostr_files::decrypt(&pointer, bytes), Some(file));
        let connected = account.shared.db.servers(account.id).await.unwrap();
        eprintln!("{connected:?}\n{}", std::fs::read_to_string(dir.join("gsignal.log")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
