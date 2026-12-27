//! Where the window's time goes: how long its frames took and which steps of them, and how soon a
//! message that was stored was on the screen. Slow frames go to the log, and all of it can be asked
//! for over a port of this machine alone, off unless the settings file has `debug_port`: a line with
//! a command brings lines of text back (`HELP`). Only times and counts are given, never a name, a
//! key or a message.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::shared::{now_ms, Shared};

/// A frame as long as this is felt: it goes to the log and to those who watch.
const SLOW_MS: f64 = 50.0;
const KEPT: usize = 200;
const EDGES: [f64; 7] = [8.0, 17.0, 34.0, 50.0, 100.0, 250.0, 1000.0];
const HELP: &str = "stats: frames by how long they took, and how soon messages were shown\nslow: the last slow frames, step by step\nwatch SECONDS: slow frames and shown messages as they happen\nbench: times what a new message costs, ten times over\n";

#[derive(Default)]
struct State {
    counts: [u64; EDGES.len() + 1],
    slow: VecDeque<String>,
    shown: VecDeque<i64>,
    watchers: Vec<Sender<String>>,
    benches: Vec<Sender<String>>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// When the oldest message the window has not drawn yet was stored, in Unix milliseconds; 0 for none.
static STORED: AtomicI64 = AtomicI64::new(0);
static BENCH: AtomicBool = AtomicBool::new(false);

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

pub fn stored() {
    let _ = STORED.compare_exchange(0, now_ms(), Ordering::Relaxed, Ordering::Relaxed);
}

/// A frame was drawn: how long it took, its steps, and whether it was the first to have new messages.
pub fn frame(ms: f64, steps: &str, arrived: bool) {
    let after = if arrived { STORED.swap(0, Ordering::Relaxed) } else { 0 };
    let after = (after > 0).then(|| now_ms() - after);
    let slow = ms >= SLOW_MS;
    let mut said = format!("frame {ms:.0} ms: {steps}");
    if let Some(after) = after {
        let _ = write!(said, "; a message was shown {after} ms after it was stored");
    }
    if slow {
        crate::log::line(&said);
    }
    with(|state| {
        state.counts[EDGES.iter().filter(|edge| ms >= **edge).count()] += 1;
        if let Some(after) = after {
            state.shown.push_back(after);
        }
        if slow || after.is_some() {
            let said = format!("{} {said}", now_ms());
            state.watchers.retain(|watcher| watcher.send(said.clone()).is_ok());
            if slow {
                state.slow.push_back(said);
            }
        }
        while state.slow.len() > KEPT {
            state.slow.pop_front();
        }
        while state.shown.len() > KEPT {
            state.shown.pop_front();
        }
    });
}

pub fn bench_wanted() -> bool {
    BENCH.swap(false, Ordering::Relaxed)
}

pub fn bench_done(said: &str) {
    with(|state| state.benches.drain(..).for_each(|asked| _ = asked.send(said.to_owned())));
}

fn stats() -> String {
    with(|state| {
        let mut out = format!("build {}\nframes", crate::update::build());
        for (i, count) in state.counts.iter().enumerate() {
            let _ = match EDGES.get(i) {
                Some(edge) => write!(out, "  under {edge} ms: {count}"),
                None => write!(out, "  longer: {count}"),
            };
        }
        let mut shown: Vec<i64> = state.shown.iter().copied().collect();
        shown.sort_unstable();
        if let (Some(half), Some(most)) = (shown.get(shown.len() / 2), shown.last()) {
            let _ = write!(out, "\nmessages shown after they were stored: {} seen, half within {half} ms, longest {most} ms", shown.len());
        }
        out + "\n"
    })
}

/// Answers on a port of this machine alone.
pub fn serve(shared: Arc<Shared>, port: u16) {
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Ok(listener) => listener,
        Err(error) => return crate::log::line(&format!("the debug port {port} was not opened: {error}")),
    };
    crate::log::line(&format!("the debug port is {port}, on this machine alone"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let shared = shared.clone();
            std::thread::spawn(move || answer(|| shared.nudge(), stream));
        }
    });
}

fn answer(nudge: impl Fn(), mut stream: TcpStream) -> Option<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut asked = String::new();
    std::io::Read::take(BufReader::new(stream.try_clone().ok()?), 100).read_line(&mut asked).ok()?;
    let mut words = asked.split_whitespace();
    let (said, answers) = channel();
    match words.next().unwrap_or_default() {
        "stats" => stream.write_all(stats().as_bytes()).ok()?,
        "slow" => stream.write_all(with(|state| state.slow.iter().fold(String::new(), |all, line| all + line + "\n")).as_bytes()).ok()?,
        "watch" => {
            let ends = Instant::now() + Duration::from_secs(words.next().and_then(|n| n.parse().ok()).unwrap_or(60).min(86_400));
            with(|state| state.watchers.push(said));
            while let Ok(line) = answers.recv_timeout(ends.saturating_duration_since(Instant::now())) {
                writeln!(stream, "{line}").ok()?;
            }
        },
        "bench" => {
            with(|state| state.benches.push(said));
            BENCH.store(true, Ordering::Relaxed);
            nudge();
            let line = answers.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| "the window did not answer\n".into());
            stream.write_all(line.as_bytes()).ok()?;
        },
        _ => stream.write_all(HELP.as_bytes()).ok()?,
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_frame_and_a_shown_message_are_told_to_who_asks() {
        let ask = |what: &str| {
            let (listener, mut out) = (TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(), String::new());
            let mut stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let served = listener.accept().unwrap().0;
            let thread = std::thread::spawn(move || answer(|| (), served));
            writeln!(stream, "{what}").unwrap();
            std::thread::sleep(Duration::from_millis(100));
            frame(3.0, "draw 3", false);
            stored();
            frame(120.0, "chat list 100, draw 20", true);
            std::io::Read::read_to_string(&mut stream, &mut out).unwrap();
            thread.join().unwrap();
            out
        };
        assert_eq!(ask("anything"), HELP);
        assert!(ask("watch 1").contains("frame 120 ms: chat list 100, draw 20; a message was shown "));
        assert!(ask("slow").contains("chat list 100"));
        assert!(ask("stats").contains("under 8 ms:"));
    }
}
