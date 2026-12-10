//! Configuration, all from environment variables (names fixed: the systemd unit, the Caddy file
//! and Docker Compose use them).
//!
//! | Name              | Default                         |
//! | ----------------- | ------------------------------- |
//! | `BIND`            | `127.0.0.1:8080`                |
//! | `DB_PATH`         | `./wedding.db`                  |
//! | `ADMIN_KEY`       | unset = admin + test mode off;  |
//! |                   | set: ≥ 16 chars, not CHANGE_ME  |
//! | `EVENT_START`     | `2026-12-12T06:00:00+05:30`     |
//! | `EVENT_END`       | `2026-12-12T23:59:59+05:30`     |
//! | `RESULTS_AT`      | `2026-12-13T18:00:00+05:30`     |
//! | `COUPLE`          | `Vikash & Hasika`               |
//! | `ALLOWED_ORIGINS` | empty = no CORS, any WS Origin  |
//! | `TRUST_PROXY`     | off (`1` = read X-Forwarded-For)|
//! | `TRUSTED_PROXIES` | `127.0.0.1/32,::1/128`          |
//! | `RUST_LOG`        | `info` (read in main.rs)        |

use std::net::SocketAddr;
use std::path::PathBuf;

use crate::util::{self, Cidr};

pub const DEFAULT_BIND: &str = "127.0.0.1:8080";
pub const DEFAULT_DB_PATH: &str = "./wedding.db";
pub const DEFAULT_EVENT_START: &str = "2026-12-12T06:00:00+05:30";
pub const DEFAULT_EVENT_END: &str = "2026-12-12T23:59:59+05:30";
/// Same as wrangler.jsonc (the Worker's own fallback for a missing RESULTS_AT is EVENT_END).
pub const DEFAULT_RESULTS_AT: &str = "2026-12-13T18:00:00+05:30";
pub const DEFAULT_COUPLE: &str = "Vikash & Hasika";
pub const DEFAULT_TRUSTED_PROXIES: &str = "127.0.0.1/32,::1/128";
/// A set ADMIN_KEY shorter than this (after trimming), or containing `CHANGE_ME`, stops the server.
pub const MIN_ADMIN_KEY_CHARS: usize = 16;
const KEY_HINT: &str = "openssl rand -hex 24";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Before,
    Open,
    Closed,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Before => "before",
            Phase::Open => "open",
            Phase::Closed => "closed",
        }
    }
}

/// Organisers' switch (EC2 server only), stored in SQLite (`control.mode`).
/// - `auto`: the phase follows EVENT_START / EVENT_END.
/// - `open` / `closed`: that phase whatever the time, until changed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Mode {
    #[default]
    Auto,
    Open,
    Closed,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Open => "open",
            Mode::Closed => "closed",
        }
    }

    /// Exactly `"auto"`, `"open"` or `"closed"`.
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "auto" => Some(Mode::Auto),
            "open" => Some(Mode::Open),
            "closed" => Some(Mode::Closed),
            _ => None,
        }
    }
}

/// What the game itself needs (the Worker's `Config`).
#[derive(Clone, Debug)]
pub struct GameConfig {
    pub start_ms: u64,
    pub end_ms: u64,
    pub results_ms: u64,
    pub start_str: String,
    pub end_str: String,
    pub results_str: String,
    pub couple: String,
    pub admin_key: Option<String>,
}

impl GameConfig {
    /// The phase in force: the schedule in `auto` mode, else the organisers' choice.
    pub fn effective_phase(&self, mode: Mode, now: u64) -> Phase {
        match mode {
            Mode::Auto => self.phase(now),
            Mode::Open => Phase::Open,
            Mode::Closed => Phase::Closed,
        }
    }

    /// Ranks are hidden while the effective phase is closed and RESULTS_AT has not come.
    pub fn ranks_hidden_in(&self, mode: Mode, now: u64) -> bool {
        self.effective_phase(mode, now) == Phase::Closed && !self.results_out(now)
    }

    /// The next moment the public board changes by itself in this mode, if any. A forced mode
    /// only changes at RESULTS_AT (`resultsOut`, and ranks shown again when forced closed).
    pub fn next_boundary_in(&self, mode: Mode, now: u64) -> Option<u64> {
        match mode {
            Mode::Auto => self.next_boundary(now),
            Mode::Open | Mode::Closed => (self.results_ms > now).then_some(self.results_ms),
        }
    }

    /// The scheduled phase (EVENT_START / EVENT_END).
    pub fn phase(&self, now: u64) -> Phase {
        if now < self.start_ms {
            Phase::Before
        } else if now <= self.end_ms {
            Phase::Open
        } else {
            Phase::Closed
        }
    }

    pub fn results_out(&self, now: u64) -> bool {
        now >= self.results_ms
    }

    /// The next moment the public board changes by itself (phase or results), if any.
    pub fn next_boundary(&self, now: u64) -> Option<u64> {
        let mut at = vec![self.start_ms, self.end_ms.saturating_add(1)];
        if self.results_ms > self.end_ms {
            at.push(self.results_ms);
        }
        at.into_iter().filter(|&t| t > now).min()
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub db_path: PathBuf,
    /// Exact origins (lowercase, no trailing slash). Empty = no CORS headers, any WS Origin.
    pub allowed_origins: Vec<String>,
    pub trust_proxy: bool,
    pub trusted_proxies: Vec<Cidr>,
    pub game: GameConfig,
}

/// A problem found while reading the environment. `fatal` ones stop the server.
#[derive(Debug, PartialEq, Eq)]
pub struct ConfigIssue {
    pub fatal: bool,
    pub message: String,
}

impl ServerConfig {
    /// Reads the configuration through `get` (`std::env::var` in main, a map in tests). Returns
    /// the config and the problems to log; a fatal problem means the config must not be used.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> (ServerConfig, Vec<ConfigIssue>) {
        let mut issues = Vec::new();
        let mut warn = |fatal: bool, message: String| issues.push(ConfigIssue { fatal, message });
        let var = |name: &str| get(name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());

        let bind_text = var("BIND").unwrap_or_else(|| DEFAULT_BIND.to_string());
        let bind = bind_text.parse::<SocketAddr>().unwrap_or_else(|_| {
            warn(true, format!("BIND={bind_text:?} is not an address:port such as 127.0.0.1:8080"));
            DEFAULT_BIND.parse().expect("default BIND parses")
        });
        let db_path = PathBuf::from(var("DB_PATH").unwrap_or_else(|| DEFAULT_DB_PATH.to_string()));

        let mut date = |name: &str, fallback: Option<(String, u64)>, default: &str| -> (String, u64) {
            if let Some(s) = var(name) {
                match util::parse_date_ms(&s) {
                    Some(ms) => return (s, ms),
                    None => warn(false, format!("{name}={s:?} is not an RFC 3339 date with an offset (e.g. 2026-12-12T06:00:00+05:30); using the default")),
                }
            }
            fallback.unwrap_or_else(|| (default.to_string(), util::parse_date_ms(default).unwrap_or(0)))
        };
        let (start_str, start_ms) = date("EVENT_START", None, DEFAULT_EVENT_START);
        let (end_str, end_ms) = date("EVENT_END", None, DEFAULT_EVENT_END);
        // Unset → the wrangler.jsonc value; set but invalid → EVENT_END, like the Worker.
        let results_fallback = var("RESULTS_AT").map(|_| (end_str.clone(), end_ms));
        let (results_str, results_ms) = date("RESULTS_AT", results_fallback, DEFAULT_RESULTS_AT);
        if end_ms < start_ms {
            warn(false, format!("EVENT_END ({end_str}) is before EVENT_START ({start_str}): the game never opens"));
        }

        // Trimmed, so a key saved with a trailing newline still matches what organisers type.
        // Unset/empty = admin off (a warning at startup). A placeholder or a short key stops the
        // server: it guards the organisers' list of every phone number.
        let admin_key = get("ADMIN_KEY").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(key) = &admin_key {
            let chars = key.chars().count();
            if key.to_ascii_uppercase().contains("CHANGE_ME") {
                warn(true, format!("ADMIN_KEY is still the placeholder; generate one with: {KEY_HINT}"));
            } else if chars < MIN_ADMIN_KEY_CHARS {
                warn(true, format!("ADMIN_KEY is too short ({chars} characters, at least {MIN_ADMIN_KEY_CHARS}); generate one with: {KEY_HINT}"));
            }
        }

        let allowed_origins: Vec<String> = var("ALLOWED_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(|o| o.trim().trim_end_matches('/').to_ascii_lowercase())
            .filter(|o| !o.is_empty())
            .collect();
        for o in &allowed_origins {
            if !(o.starts_with("https://") || o.starts_with("http://")) || o[o.find("//").unwrap_or(0) + 2..].contains('/') {
                warn(false, format!("ALLOWED_ORIGINS entry {o:?} does not look like an origin (scheme://host[:port])"));
            }
        }

        let trust_proxy = matches!(var("TRUST_PROXY").as_deref().map(str::to_ascii_lowercase).as_deref(), Some("1" | "true" | "yes" | "on"));
        let proxies_text = var("TRUSTED_PROXIES").unwrap_or_else(|| DEFAULT_TRUSTED_PROXIES.to_string());
        let mut trusted_proxies = Vec::new();
        for part in proxies_text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match Cidr::parse(part) {
                Some(c) => trusted_proxies.push(c),
                None => warn(true, format!("TRUSTED_PROXIES entry {part:?} is not a CIDR such as 172.30.10.0/24")),
            }
        }

        let cfg = ServerConfig {
            bind,
            db_path,
            allowed_origins,
            trust_proxy,
            trusted_proxies,
            game: GameConfig {
                start_ms,
                end_ms,
                results_ms,
                start_str,
                end_str,
                results_str,
                couple: var("COUPLE").unwrap_or_else(|| DEFAULT_COUPLE.to_string()),
                admin_key,
            },
        };
        (cfg, issues)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(vars: &[(&str, &str)]) -> (ServerConfig, Vec<ConfigIssue>) {
        let map: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        ServerConfig::from_env(|k| map.get(k).cloned())
    }

    #[test]
    fn defaults() {
        let (c, issues) = cfg(&[]);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(c.bind.to_string(), "127.0.0.1:8080");
        assert_eq!(c.db_path, PathBuf::from("./wedding.db"));
        assert_eq!(c.game.start_str, DEFAULT_EVENT_START);
        assert_eq!(c.game.end_str, DEFAULT_EVENT_END);
        assert_eq!(c.game.results_str, DEFAULT_RESULTS_AT);
        assert_eq!(c.game.couple, "Vikash & Hasika");
        assert_eq!(c.game.admin_key, None);
        assert!(c.allowed_origins.is_empty());
        assert!(!c.trust_proxy);
        assert_eq!(c.trusted_proxies.iter().map(ToString::to_string).collect::<Vec<_>>(), ["127.0.0.1/32", "::1/128"]);
        assert_eq!(c.game.phase(c.game.start_ms - 1), Phase::Before);
        assert_eq!(c.game.phase(c.game.start_ms), Phase::Open);
        assert_eq!(c.game.phase(c.game.end_ms), Phase::Open);
        assert_eq!(c.game.phase(c.game.end_ms + 1), Phase::Closed);
        assert!(c.game.ranks_hidden_in(Mode::Auto, c.game.end_ms + 1));
        assert!(!c.game.ranks_hidden_in(Mode::Auto, c.game.results_ms));
    }

    #[test]
    fn values_and_fallbacks() {
        let (c, issues) = cfg(&[
            ("BIND", "0.0.0.0:8080"),
            ("DB_PATH", "/data/wedding.db"),
            ("ADMIN_KEY", "  0123456789abcdef\n"),
            ("EVENT_END", "2026-12-12T22:00:00+05:30"),
            ("RESULTS_AT", "tomorrow"),
            ("ALLOWED_ORIGINS", "https://Leo-Mart.example.workers.dev/, https://zhimart.in ,"),
            ("TRUST_PROXY", "1"),
            ("TRUSTED_PROXIES", "172.30.10.0/24"),
        ]);
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert!(!issues[0].fatal && issues[0].message.contains("RESULTS_AT"));
        assert_eq!(c.bind.to_string(), "0.0.0.0:8080");
        assert_eq!(c.game.admin_key.as_deref(), Some("0123456789abcdef"));
        assert_eq!((c.game.results_str.as_str(), c.game.results_ms), (c.game.end_str.as_str(), c.game.end_ms));
        assert_eq!(c.allowed_origins, ["https://leo-mart.example.workers.dev", "https://zhimart.in"]);
        assert!(c.trust_proxy);
        assert_eq!(c.trusted_proxies.len(), 1);
    }

    #[test]
    fn fatal_problems() {
        let (_, issues) = cfg(&[("BIND", "localhost")]);
        assert!(issues.iter().any(|i| i.fatal));
        let (_, issues) = cfg(&[("TRUSTED_PROXIES", "172.30.10.0/24,docker")]);
        assert!(issues.iter().any(|i| i.fatal));
    }

    #[test]
    fn admin_key_rules() {
        let fatal = |key: &str| {
            let (_, issues) = cfg(&[("ADMIN_KEY", key)]);
            issues.iter().any(|i| i.fatal && i.message.contains("openssl rand -hex 24") && !i.message.contains(key.trim()))
        };
        assert!(fatal("CHANGE_ME"));
        assert!(fatal("change_me_change_me_please"));
        assert!(fatal("dev"));
        assert!(fatal("  0123456789abcde  "), "15 characters after trimming");
        assert!(!fatal("0123456789abcdef"));
        assert!(!fatal("தமிழ்தமிழ்தமிழ்தமிழ்"), "counted in characters, not bytes");
        // Unset or blank: admin off, not an error.
        for key in [None, Some("   ")] {
            let (c, issues) = match key {
                Some(k) => cfg(&[("ADMIN_KEY", k)]),
                None => cfg(&[]),
            };
            assert!(issues.is_empty());
            assert_eq!(c.game.admin_key, None);
        }
    }

    #[test]
    fn effective_phase_in_every_mode() {
        let (c, _) = cfg(&[]);
        let g = &c.game;
        let (before, during, after_end, after_results) = (g.start_ms - 1, g.start_ms + 1, g.end_ms + 1, g.results_ms + 1);
        use Phase::*;
        for (mode, want) in [
            (Mode::Auto, [Before, Open, Closed, Closed]),
            (Mode::Open, [Open, Open, Open, Open]),
            (Mode::Closed, [Closed, Closed, Closed, Closed]),
        ] {
            let got = [before, during, after_end, after_results].map(|t| g.effective_phase(mode, t));
            assert_eq!(got, want, "{mode:?}");
        }
        // Ranks: hidden only while (effectively) closed before RESULTS_AT.
        assert_eq!([before, during, after_end, after_results].map(|t| g.ranks_hidden_in(Mode::Auto, t)), [false, false, true, false]);
        assert_eq!([before, during, after_end, after_results].map(|t| g.ranks_hidden_in(Mode::Closed, t)), [true, true, true, false]);
        assert_eq!([before, during, after_end, after_results].map(|t| g.ranks_hidden_in(Mode::Open, t)), [false, false, false, false]);
        // A forced mode only changes the board by itself at RESULTS_AT.
        assert_eq!(g.next_boundary_in(Mode::Closed, before), Some(g.results_ms));
        assert_eq!(g.next_boundary_in(Mode::Open, after_results), None);
        assert_eq!(g.next_boundary_in(Mode::Auto, before), Some(g.start_ms));
        assert_eq!(Mode::parse("closed"), Some(Mode::Closed));
        assert_eq!(Mode::parse("Closed"), None);
    }

    #[test]
    fn boundaries() {
        let (c, _) = cfg(&[]);
        let g = &c.game;
        assert_eq!(g.next_boundary(0), Some(g.start_ms));
        assert_eq!(g.next_boundary(g.start_ms), Some(g.end_ms + 1));
        assert_eq!(g.next_boundary(g.end_ms + 1), Some(g.results_ms));
        assert_eq!(g.next_boundary(g.results_ms), None);
    }
}
