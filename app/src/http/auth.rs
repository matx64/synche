use crate::identity::TOKEN_LEN;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::json;
use std::sync::{Arc, Mutex as StdMutex};

pub const TICKET_TTL_MS: i64 = 60_000;
pub const MAX_LIVE_TICKETS: usize = 4;
pub const TICKET_BYTES: usize = 16;
pub const COOKIE_PREFIX: &str = "synche_session_";
pub const MAX_LIVE_SESSIONS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Redeem {
    Ok,
    Unknown,
}

struct Ticket {
    value: [u8; TICKET_BYTES],
    at_ms: i64,
}

pub struct Auth {
    token: [u8; TOKEN_LEN],
    tickets: StdMutex<Vec<Ticket>>,
    sessions: StdMutex<Vec<String>>,
}

impl Auth {
    pub fn new(token: [u8; TOKEN_LEN]) -> Arc<Self> {
        Arc::new(Self {
            token,
            tickets: StdMutex::new(Vec::new()),
            sessions: StdMutex::new(Vec::new()),
        })
    }

    pub fn token_matches(&self, presented: &str) -> bool {
        let Some(bytes) = hex_decode(presented) else {
            return false;
        };
        bytes.len() == TOKEN_LEN && constant_time_eq(&bytes, &self.token)
    }

    pub fn issue(&self, now_ms: i64) -> Option<String> {
        let mut tickets = self.tickets.lock().expect("ticket lock");
        tickets.retain(|ticket| now_ms - ticket.at_ms < TICKET_TTL_MS);
        if tickets.len() >= MAX_LIVE_TICKETS {
            return None;
        }
        let mut value = [0u8; TICKET_BYTES];
        getrandom::fill(&mut value).ok()?;
        tickets.push(Ticket {
            value,
            at_ms: now_ms,
        });
        Some(hex_encode(&value))
    }

    pub fn redeem(&self, presented: &str, now_ms: i64) -> Redeem {
        let Some(bytes) = hex_decode(presented) else {
            return Redeem::Unknown;
        };
        if bytes.len() != TICKET_BYTES {
            return Redeem::Unknown;
        }
        let mut tickets = self.tickets.lock().expect("ticket lock");
        tickets.retain(|ticket| now_ms - ticket.at_ms < TICKET_TTL_MS);
        let mut found = None;
        for (position, ticket) in tickets.iter().enumerate() {
            if constant_time_eq(&bytes, &ticket.value) {
                found = Some(position);
            }
        }
        match found {
            Some(position) => {
                tickets.remove(position);
                Redeem::Ok
            }
            None => Redeem::Unknown,
        }
    }

    pub fn ticket_live(&self, presented: &str, now_ms: i64) -> bool {
        let Some(bytes) = hex_decode(presented) else {
            return false;
        };
        if bytes.len() != TICKET_BYTES {
            return false;
        }
        let tickets = self.tickets.lock().expect("ticket lock");
        tickets.iter().any(|ticket| {
            constant_time_eq(&bytes, &ticket.value) && now_ms - ticket.at_ms < TICKET_TTL_MS
        })
    }

    pub fn new_cookie(&self, port: u16) -> String {
        let mut value = [0u8; 32];
        getrandom::fill(&mut value).expect("OS entropy is unavailable");
        let text = hex_encode(&value);
        {
            let mut sessions = self.sessions.lock().expect("session lock");
            if sessions.len() >= MAX_LIVE_SESSIONS {
                sessions.remove(0);
            }
            sessions.push(text.clone());
        }
        format!("{COOKIE_PREFIX}{port}={text}; HttpOnly; SameSite=Strict; Path=/")
    }

    pub fn cookie_valid(&self, headers: &HeaderMap, port: u16) -> bool {
        let Some(value) = cookie_value(headers, port) else {
            return false;
        };
        let sessions = self.sessions.lock().expect("session lock");
        sessions.iter().any(|known| {
            known.len() == value.len() && constant_time_eq(known.as_bytes(), value.as_bytes())
        })
    }
}

fn cookie_value(headers: &HeaderMap, port: u16) -> Option<&str> {
    let name = format!("{COOKIE_PREFIX}{port}=");
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .map(str::trim)
        .find_map(|part| part.strip_prefix(&name).filter(|value| !value.is_empty()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = 0u8;
    let len = a.len().max(b.len());
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        diff |= left ^ right;
    }
    diff == 0
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !text.is_ascii() || !bytes.len().is_multiple_of(2) || bytes.len() > 2 * TOKEN_LEN {
        return None;
    }
    let out = (0..bytes.len() / 2)
        .map(|index| u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    Some(out)
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        axum::Json(json!({ "error": code, "message": message })),
    )
        .into_response()
}

fn unauthorized() -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "Sign in with `synche open` to run this action.",
    )
}

pub async fn issue_ticket(
    State(state): State<std::sync::Arc<super::HttpState>>,
    headers: HeaderMap,
) -> Response {
    let token = headers
        .get("x-synche-token")
        .and_then(|value| value.to_str().ok());
    let Some(token) = token else {
        return unauthorized();
    };
    if !state.auth.token_matches(token) {
        return unauthorized();
    }
    let now = state.clock.now_ms();
    match state.auth.issue(now) {
        Some(ticket) => axum::Json(json!({ "ticket": ticket })).into_response(),
        None => error(
            StatusCode::from_u16(429).expect("429 is a valid status code"),
            "ticket_cap",
            "Too many live tickets; wait a minute and try again.",
        ),
    }
}

pub async fn ticket_status(
    State(state): State<std::sync::Arc<super::HttpState>>,
    body: axum::Json<TicketBody>,
) -> Response {
    let live = state.auth.ticket_live(&body.ticket, state.clock.now_ms());
    axum::Json(json!({ "live": live })).into_response()
}

#[derive(Deserialize)]
pub struct TicketBody {
    pub ticket: String,
}

const PASTE_FORM: &str = r#"<!doctype html>
<html><head><meta charset="utf-8"><title>Synche sign-in</title></head>
<body><h1>Synche sign-in</h1>
<p>Paste the ticket printed by <code>synche open --paste</code>:</p>
<form method="POST" action="/auth"><input name="ticket" autofocus><button type="submit">Sign in</button></form>
</body></html>"#;

pub async fn paste_form() -> Response {
    axum::response::Html(PASTE_FORM).into_response()
}

pub async fn redeem(
    State(state): State<std::sync::Arc<super::HttpState>>,
    body: String,
) -> Response {
    let ticket = parse_form_ticket(&body);
    let outcome = match ticket {
        Some(ticket) => state.auth.redeem(&ticket, state.clock.now_ms()),
        None => Redeem::Unknown,
    };
    match outcome {
        Redeem::Ok => {
            let mut response = Response::builder()
                .status(StatusCode::SEE_OTHER)
                .header(header::LOCATION, "/")
                .body(axum::body::Body::empty())
                .expect("static redirect response builds");
            let cookie = state.auth.new_cookie(state.http_port);
            if let Ok(value) = header::HeaderValue::from_str(&cookie) {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
            response
        }
        Redeem::Unknown => error(
            StatusCode::UNAUTHORIZED,
            "bad_ticket",
            "This ticket is wrong, expired, or already used.",
        ),
    }
}

fn parse_form_ticket(body: &str) -> Option<String> {
    for part in body.split('&') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        if name == "ticket" && !value.is_empty() {
            return Some(value.trim().to_string());
        }
    }
    None
}
