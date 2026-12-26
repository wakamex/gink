//! Which public Nostr relays carry private messages: run it with tools/relay-check [--rounds N] [RELAY...].
//!
//! On each relay by itself two people made for the occasion write to each other as NIP-17 has it, and
//! each then asks for their messages on a new connection, as a program does that was closed meanwhile.
//! A relay can say it took a message and not have it afterwards, so what counts is what is given back.
//! Also tried: whether a message comes at once to whoever is connected, whether a burst of copies is
//! taken, as a message to a group is, and whether a relay list (kind 10050) can be found again, without
//! which nobody can write to its owner. The keys are thrown away; the messages say "relay check".

use std::time::{Duration, Instant};

use futures::StreamExt;
use nostr::nips::nip59::{GiftWrapBuilder, UnwrappedGift};
use nostr::prelude::*;
use nostr_sdk::prelude::{Client, ClientBuilder, ClientNotification, SignerAuthenticator};

const CANDIDATES: &[&str] = &[
    "wss://relay.primal.net", "wss://relay.ditto.pub", "wss://nostr.data.haus", "wss://nos.lol", "wss://offchain.pub",
    "wss://nostr.bitcoiner.social", "wss://relay.damus.io", "wss://relay.snort.social", "wss://relay.nostr.net",
    "wss://nostr.mom", "wss://nostr.oxtr.dev", "wss://auth.nostr1.com", "wss://inbox.nostr.wine", "wss://yabu.me",
];
const ANSWER: Duration = Duration::from_secs(8);
/// How long a relay has to be able to give back what it took.
const SETTLE: Duration = Duration::from_millis(1500);
const BURST: usize = 12;

struct Found {
    relay: String,
    list: bool,
    /// Of the messages written one at a time: how many the relay said it took, gave back later, and
    /// gave at once to whoever was connected.
    taken: usize,
    held: usize,
    live: Vec<Duration>,
    burst: usize,
    written: usize,
    /// The first thing it refused, or why it could not be tried.
    said: String,
}

impl Found {
    fn passed(&self) -> bool {
        self.written > 0 && self.list && self.held == self.written && self.live.len() == self.written && self.burst == BURST
    }
}

async fn connect(relay: &str, keys: &Keys) -> Result<Client, String> {
    let client = ClientBuilder::new().authenticator(SignerAuthenticator::new(keys.clone())).build();
    client.add_relay(relay).await.map_err(|e| e.to_string())?;
    match client.try_connect().timeout(ANSWER).await.failed.into_values().next() {
        Some(error) => Err(error),
        None => Ok(client),
    }
}

/// Puts an event on the relay; the relay's words when it refuses.
async fn put(client: &Client, event: &Event) -> Result<(), String> {
    let sent = client.send_event(event).ok_timeout(ANSWER).await.map_err(|e| e.to_string())?;
    sent.failed.into_values().next().map_or(Ok(()), Err)
}

fn wrap(from: &Keys, to: &Keys, text: &str) -> Event {
    let rumor = EventBuilder::new(Kind::PrivateDirectMessage, text).tag(Tag::public_key(to.public_key())).finalize_unsigned(from.public_key());
    GiftWrapBuilder::new(to.public_key(), rumor).finalize(from).expect("a wrap")
}

fn wraps_to(keys: &Keys) -> Filter {
    Filter::new().kind(Kind::GiftWrap).pubkey(keys.public_key())
}

fn opened(keys: &Keys, wrap: &Event) -> Option<String> {
    UnwrappedGift::from_gift_wrap(keys, wrap).ok().map(|gift| gift.rumor.content)
}

/// The texts of what the relay gives somebody who connects anew.
async fn given(relay: &str, keys: &Keys) -> Result<Vec<String>, String> {
    let client = connect(relay, keys).await?;
    let events = client.fetch_events(wraps_to(keys)).timeout(ANSWER).await.map_err(|e| e.to_string());
    client.shutdown().await;
    Ok(events?.iter().filter_map(|e| opened(keys, e)).collect())
}

async fn check(relay: &str, rounds: usize) -> Found {
    let mut found = Found { relay: relay.into(), list: false, taken: 0, held: 0, live: vec![], burst: 0, written: 0, said: String::new() };
    if let Err(error) = check_into(relay, rounds, &mut found).await
        && found.said.is_empty()
    {
        found.said = error;
    }
    found
}

async fn check_into(relay: &str, rounds: usize, found: &mut Found) -> Result<(), String> {
    let people = [Keys::generate(), Keys::generate()];
    let clients = [connect(relay, &people[0]).await?, connect(relay, &people[1]).await?];
    let list = EventBuilder::new(Kind::InboxRelays, "").tag(Tag::parse(["relay", relay]).expect("a tag")).finalize(&people[0]).expect("a list");
    if let Err(error) = put(&clients[0], &list).await {
        found.said = error;
    }
    for i in 0..2 {
        // (a wrap is dated up to two days back, so all of them are asked for)
        let _ = clients[i].subscribe(wraps_to(&people[i])).await;
    }
    let mut expected = [vec![], vec![]];
    for round in 0..rounds {
        for from in 0..2 {
            let to = 1 - from;
            let text = format!("relay check {round} {from}");
            let mut coming = clients[to].notifications();
            let began = Instant::now();
            found.written += 1;
            match put(&clients[from], &wrap(&people[from], &people[to], &text)).await {
                Ok(()) => found.taken += 1,
                Err(error) => {
                    if found.said.is_empty() {
                        found.said = error;
                    }
                    continue;
                },
            }
            let arrived = async {
                while let Some(notification) = coming.next().await {
                    if let ClientNotification::Event { event, .. } = notification
                        && opened(&people[to], &event).as_deref() == Some(&text)
                    {
                        return;
                    }
                }
            };
            if tokio::time::timeout(ANSWER / 2, arrived).await.is_ok() {
                found.live.push(began.elapsed());
            }
            expected[to].push(text);
        }
    }
    tokio::time::sleep(SETTLE).await;
    for to in 0..2 {
        let texts = given(relay, &people[to]).await?;
        found.held += expected[to].iter().filter(|text| texts.contains(text)).count();
    }
    let lists = clients[1].fetch_events(Filter::new().kind(Kind::InboxRelays).author(people[0].public_key())).timeout(ANSWER).await.map_err(|e| e.to_string())?;
    found.list = lists.iter().any(|held| held.id == list.id);
    // A burst, to somebody of their own so that it is counted alone.
    let group = Keys::generate();
    let copies: Vec<Event> = (0..BURST).map(|i| wrap(&people[0], &group, &format!("relay check burst {i}"))).collect();
    for result in futures::future::join_all(copies.iter().map(|copy| put(&clients[0], copy))).await {
        if let Err(error) = result
            && found.said.is_empty()
        {
            found.said = error;
        }
    }
    tokio::time::sleep(SETTLE).await;
    found.burst = given(relay, &group).await?.len();
    for client in clients {
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let (mut rounds, mut relays, mut args) = (3, vec![], std::env::args().skip(1));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rounds" => rounds = args.next().and_then(|n| n.parse().ok()).unwrap_or(3),
            relay if relay.starts_with("wss://") || relay.starts_with("ws://") => relays.push(arg),
            _ => return eprintln!("usage: relay-check [--rounds N] [wss://RELAY...]"),
        }
    }
    if relays.is_empty() {
        relays = CANDIDATES.iter().map(|r| r.to_string()).collect();
    }
    let mut found = futures::future::join_all(relays.iter().map(|relay| check(relay, rounds))).await;
    found.sort_by_key(|f| (!f.passed(), usize::MAX - f.held, usize::MAX - f.burst));
    println!("{:<32} {:<6} {:>6} {:>6} {:>6} {:>9} {:>6}  {:<5} first refusal", "relay", "result", "taken", "held", "live", "median", "burst", "list");
    for f in &mut found {
        f.live.sort();
        let median = f.live.get(f.live.len() / 2).map_or("-".into(), |d| format!("{} ms", d.as_millis()));
        let of = |n: usize, all: usize| format!("{n}/{all}");
        let said: String = f.said.chars().map(|c| if c.is_control() { ' ' } else { c }).take(90).collect();
        println!("{:<32} {:<6} {:>6} {:>6} {:>6} {:>9} {:>6}  {:<5} {said}", f.relay, if f.passed() { "pass" } else { "fail" }, of(f.taken, f.written), of(f.held, f.written), of(f.live.len(), f.written), median, of(f.burst, BURST), if f.list { "yes" } else { "no" });
    }
}
