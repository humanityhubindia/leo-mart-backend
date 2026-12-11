//! Shop orders (EC2 server only; the Cloudflare Worker has none). Contract: backend/API.md,
//! "Orders".
//!
//! - `POST /orders` (public): validate, price, store, answer `201` (or `200` with the first order
//!   for a double tap).
//! - `GET /admin/orders` and `POST /admin/orders/status` (admin key).
//!
//! The server prices every order itself and ignores any price a client sends: ₹2,000 a blazer, or
//! ₹1,500 a blazer when the order has 5 or more in total (any mix of colours and sizes). Delivery
//! is free to Tamil Nadu and ₹40 an order anywhere else. Cash on delivery.
//!
//! Orders are rows in the game's SQLite file (`orders` table, see db.rs), written and fsynced
//! before the answer, so they survive a restart and are in every backup. The game's reset never
//! touches them. Requests run under the game's lock like every other request, so order numbers
//! are handed out strictly in turn.

use std::collections::{BTreeMap, HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db::Db;
use crate::game::{admin_refusal, error_body, Answer, Method, Req};
use crate::util::{iso, log_phone, Iso};

/// Request body limit for `POST /orders` (every other path: 8 KB).
pub const ORDER_MAX_BODY_BYTES: usize = 16 * 1024;

/// Rupees per blazer.
pub const PRICE: u32 = 2_000;
/// Rupees per blazer when the order has [`BULK_MIN_QTY`] or more blazers in total.
pub const BULK_PRICE: u32 = 1_500;
pub const BULK_MIN_QTY: u32 = 5;
/// Rupees per order outside Tamil Nadu.
pub const DELIVERY_FEE: u32 = 40;

const MAX_NAME_CHARS: usize = 60;
const MAX_LINES: usize = 20;
const MAX_LINE_QTY: u64 = 10;
const MAX_TOTAL_QTY: u32 = 100;
/// New orders per client network (IPv4 address or IPv6 /64, as for the game) in any 10 minutes.
const ORDERS_PER_WINDOW: usize = 20;
const ORDER_WINDOW_MS: u64 = 10 * 60 * 1000;
/// The same phone with the same items again within this time gets the first order back.
const REPEAT_WINDOW_MS: u64 = 2 * 60 * 1000;
/// India Standard Time, UTC+05:30 (no daylight saving).
const IST_OFFSET_MS: u64 = (5 * 60 + 30) * 60 * 1000;

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    New,
    Confirmed,
    Shipped,
    Delivered,
    Cancelled,
}

impl Status {
    pub const ALL: [Status; 5] = [Status::New, Status::Confirmed, Status::Shipped, Status::Delivered, Status::Cancelled];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::New => "new",
            Status::Confirmed => "confirmed",
            Status::Shipped => "shipped",
            Status::Delivered => "delivered",
            Status::Cancelled => "cancelled",
        }
    }

    /// Exactly one of the five lowercase names.
    pub fn parse(s: &str) -> Option<Status> {
        Status::ALL.into_iter().find(|st| st.as_str() == s)
    }
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Customer {
    pub name: String,
    /// 10 digits.
    pub phone: String,
    /// `""` = none given.
    pub email: String,
}

#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Address {
    pub line1: String,
    pub line2: String,
    pub landmark: String,
    pub city: String,
    pub state: String,
    pub pincode: String,
}

/// One order line as stored (the `items` JSON column) and listed to the admin.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub product_id: String,
    pub colour: String,
    pub size: String,
    pub qty: u32,
    pub unit_price: u32,
    pub line_total: u32,
}

/// A stored order: what `GET /admin/orders` lists.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Order {
    pub order_id: String,
    pub created_at: Iso,
    pub updated_at: Iso,
    pub status: Status,
    pub customer: Customer,
    pub address: Address,
    pub items: Vec<Item>,
    pub note: String,
    pub unit_price: u32,
    pub total_qty: u32,
    pub subtotal: u32,
    pub delivery: u32,
    pub total: u32,
}

/// The answer to `POST /orders`: `201` for a new order, `200` for a repeat.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Placed<'a> {
    order_id: &'a str,
    created_at: Iso,
    unit_price: u32,
    total_qty: u32,
    subtotal: u32,
    delivery: u32,
    total: u32,
    status: Status,
}

impl Order {
    fn placed(&self) -> Placed<'_> {
        Placed {
            order_id: &self.order_id,
            created_at: self.created_at,
            unit_price: self.unit_price,
            total_qty: self.total_qty,
            subtotal: self.subtotal,
            delivery: self.delivery,
            total: self.total,
            status: self.status,
        }
    }
}

/// A line of a valid order request (no prices: the server sets them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub product_id: String,
    pub colour: String,
    pub size: String,
    pub qty: u32,
}

/// A valid order request, cleaned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewOrder {
    pub customer: Customer,
    pub address: Address,
    pub lines: Vec<Line>,
    pub note: String,
}

/// Every amount of an order, in rupees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quote {
    pub unit_price: u32,
    pub total_qty: u32,
    pub subtotal: u32,
    pub delivery: u32,
    pub total: u32,
}

/// ₹2,000 a blazer, or ₹1,500 a blazer for 5 or more in the order.
pub fn unit_price(total_qty: u32) -> u32 {
    if total_qty >= BULK_MIN_QTY {
        BULK_PRICE
    } else {
        PRICE
    }
}

/// Free to Tamil Nadu, else ₹40 an order.
pub fn delivery_fee(state: &str) -> u32 {
    if is_tamil_nadu(state) {
        0
    } else {
        DELIVERY_FEE
    }
}

/// "Tamil Nadu" in any letter case, ignoring spaces around it and extra spaces inside it.
fn is_tamil_nadu(state: &str) -> bool {
    let mut words = state.split_whitespace();
    matches!((words.next(), words.next(), words.next()),
        (Some(a), Some(b), None) if a.eq_ignore_ascii_case("tamil") && b.eq_ignore_ascii_case("nadu"))
}

pub fn quote(lines: &[Line], state: &str) -> Quote {
    let total_qty: u32 = lines.iter().map(|l| l.qty).sum();
    let unit_price = unit_price(total_qty);
    let subtotal = unit_price * total_qty;
    let delivery = delivery_fee(state);
    Quote { unit_price, total_qty, subtotal, delivery, total: subtotal + delivery }
}

/// `ZM-261211-007`: the India date (YYMMDD) and the number within that day (3 digits, then 4).
pub fn order_id(ist_day: &str, seq: u32) -> String {
    format!("ZM-{ist_day}-{seq:03}")
}

/// The India date of a server time as `YYMMDD`.
pub fn ist_day(now: u64) -> String {
    let d = iso(now + IST_OFFSET_MS); // 2026-12-11T…
    format!("{}{}{}", &d[2..4], &d[5..7], &d[8..10])
}

/// The item set as one string, for the double-tap check: lines merged by product, colour and
/// size, in a fixed order (so the same items in another order still match).
pub fn items_key(lines: &[Line]) -> String {
    let mut merged: BTreeMap<(&str, &str, &str), u32> = BTreeMap::new();
    for l in lines {
        *merged.entry((&l.product_id, &l.colour, &l.size)).or_default() += l.qty;
    }
    Value::Array(merged.into_iter().map(|((p, c, s), q)| json!([p, c, s, q])).collect()).to_string()
}

// ---------------------------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------------------------

/// Trimmed, with `\r\n` and `\r` as `\n` and every other control character as a space.
fn clean(s: &str) -> String {
    let s: String = s
        .replace("\r\n", "\n")
        .chars()
        .map(|c| match c {
            '\n' | '\r' => '\n',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    s.trim().to_string()
}

/// A text field of `obj`, cleaned. Missing or `null` = `""`. A number is accepted (as its digits)
/// only where `numbers` is set (phone, pincode, size); any other JSON type = `None` (invalid).
fn text(obj: Option<&Value>, key: &str, numbers: bool) -> Option<String> {
    match obj.and_then(|o| o.get(key)) {
        None | Some(Value::Null) => Some(String::new()),
        Some(Value::String(s)) => Some(clean(s)),
        Some(Value::Number(n)) if numbers => Some(n.to_string()),
        Some(_) => None,
    }
}

/// A text field with `min..=max` characters (Unicode scalar values, as for the game's names).
fn sized(obj: Option<&Value>, key: &str, min: usize, max: usize) -> Option<String> {
    text(obj, key, false).filter(|s| (min..=max).contains(&s.chars().count()))
}

/// The game's name rules (`zhi_game::normalize_name`: trim, collapse inner whitespace, drop
/// control and invisible formatting characters and `<` `>`), with a 60-character limit instead
/// of the game's 40. Each character is put through the game's own function, so the two never
/// disagree on what is dropped.
fn normalize_name(input: &str) -> Option<String> {
    let mut out = String::new();
    let (mut count, mut pending_space, mut visible) = (0usize, false, false);
    let mut buf = [0u8; 4];
    for ch in input.chars() {
        if ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        // Zero-width (non-)joiners are kept, as by the game, but do not make a name visible.
        let joiner = matches!(ch, '\u{200C}' | '\u{200D}');
        if !joiner && zhi_game::normalize_name(ch.encode_utf8(&mut buf)).is_none() {
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
            count += 1;
        }
        pending_space = false;
        out.push(ch);
        count += 1;
        if count > MAX_NAME_CHARS {
            return None;
        }
        visible |= !joiner;
    }
    visible.then_some(out)
}

/// Basic: at most 100 characters, no spaces, one `@` with something on each side.
fn email_ok(e: &str) -> bool {
    e.chars().count() <= 100
        && !e.chars().any(char::is_whitespace)
        && matches!(e.split_once('@'), Some((user, host)) if !user.is_empty() && !host.is_empty() && !host.contains('@'))
}

/// Six digits, not starting with 0.
fn pincode_ok(p: &str) -> bool {
    p.len() == 6 && p.bytes().all(|b| b.is_ascii_digit()) && !p.starts_with('0')
}

/// `^bz-\d{3}$`
fn product_id_ok(p: &str) -> bool {
    p.len() == 6 && p.starts_with("bz-") && p.bytes().skip(3).all(|b| b.is_ascii_digit())
}

/// Checks and cleans an order body. `Err` is the first bad field as a dotted path, e.g.
/// `address.pincode` or `items[0].qty` (`items` for the list itself or a total over 100).
/// Unknown fields, prices included, are ignored.
pub fn validate(body: &Value) -> Result<NewOrder, String> {
    let need = |v: Option<String>, field: &str| v.ok_or_else(|| field.to_string());
    let customer = body.get("customer");
    let address = body.get("address");

    let name = need(text(customer, "name", false).and_then(|s| normalize_name(&s)), "customer.name")?;
    let phone = need(text(customer, "phone", true).and_then(|s| zhi_game::normalize_phone(&s)), "customer.phone")?;
    let email = need(text(customer, "email", false).filter(|e| e.is_empty() || email_ok(e)), "customer.email")?;

    let line1 = need(sized(address, "line1", 1, 200), "address.line1")?;
    let line2 = need(sized(address, "line2", 0, 200), "address.line2")?;
    let landmark = need(sized(address, "landmark", 0, 200), "address.landmark")?;
    let city = need(sized(address, "city", 1, 60), "address.city")?;
    let state = need(sized(address, "state", 1, 40), "address.state")?;
    let pincode = need(text(address, "pincode", true).filter(|p| pincode_ok(p)), "address.pincode")?;

    let Some(list) = body.get("items").and_then(Value::as_array).filter(|a| (1..=MAX_LINES).contains(&a.len())) else {
        return Err("items".to_string());
    };
    let mut lines = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let at = |field: &str| format!("items[{i}].{field}");
        let item = Some(item);
        let product_id = text(item, "productId", false).filter(|p| product_id_ok(p)).ok_or_else(|| at("productId"))?;
        let colour = sized(item, "colour", 1, 30).ok_or_else(|| at("colour"))?;
        let size = text(item, "size", true).filter(|s| (1..=10).contains(&s.chars().count())).ok_or_else(|| at("size"))?;
        let qty = item
            .and_then(|v| v.get("qty"))
            .and_then(Value::as_u64)
            .filter(|q| (1..=MAX_LINE_QTY).contains(q))
            .ok_or_else(|| at("qty"))?;
        lines.push(Line { product_id, colour, size, qty: qty as u32 });
    }
    if lines.iter().map(|l| l.qty).sum::<u32>() > MAX_TOTAL_QTY {
        return Err("items".to_string());
    }
    let note = need(sized(Some(body), "note", 0, 300), "note")?;

    Ok(NewOrder {
        customer: Customer { name, phone, email },
        address: Address { line1, line2, landmark, city, state, pincode },
        lines,
        note,
    })
}

// ---------------------------------------------------------------------------------------------
// Rate limit
// ---------------------------------------------------------------------------------------------

/// At most `max` events per client in any `window_ms`, exactly: the times of each client's last
/// `max` events are kept. (The game's [`crate::game::Limiter`] lets a client go on at one event
/// per `window / max` after the first burst, which would allow ~2× in one window.)
pub struct WindowLimiter {
    max: usize,
    window_ms: u64,
    hits: HashMap<String, VecDeque<u64>>,
}

impl WindowLimiter {
    pub fn new(max: usize, window_ms: u64) -> WindowLimiter {
        WindowLimiter { max, window_ms, hits: HashMap::new() }
    }

    pub fn allows(&self, client: &str, now: u64) -> bool {
        self.hits.get(client).is_none_or(|times| times.iter().filter(|&&t| t + self.window_ms > now).count() < self.max)
    }

    pub fn hit(&mut self, client: &str, now: u64) {
        let window = self.window_ms;
        if self.hits.len() >= 10_000 {
            self.hits.retain(|_, times| times.back().is_some_and(|&t| t + window > now));
        }
        let times = self.hits.entry(client.to_string()).or_default();
        times.retain(|&t| t + window > now);
        times.push_back(now);
        while times.len() > self.max {
            times.pop_front();
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------------------------

/// The paths (after `/api/wedding`) this module answers.
pub fn owns(path: &str) -> bool {
    path == "/orders" || path == "/admin/orders" || path.starts_with("/admin/orders/")
}

/// Orders state kept in memory: only the per-network limit (the orders themselves are in SQLite).
pub struct Orders {
    limiter: WindowLimiter,
}

impl Default for Orders {
    fn default() -> Orders {
        Orders { limiter: WindowLimiter::new(ORDERS_PER_WINDOW, ORDER_WINDOW_MS) }
    }
}

type Reply = Result<(u16, String), String>;

fn err(status: u16, code: &str) -> Reply {
    Ok((status, error_body(code)))
}

fn to_json<T: Serialize>(v: &T) -> Result<String, String> {
    serde_json::to_string(v).map_err(|e| e.to_string())
}

impl Orders {
    /// Answers one request to an [`owns`] path. Changes are stored before the answer.
    pub fn handle(&mut self, db: &Db, req: &Req, now: u64) -> Answer {
        let who = req.client.unwrap_or("-");
        let reply = if let Some(admin_path) = req.path.strip_prefix("/admin/") {
            match admin_refusal(req.admin, admin_path, who) {
                Some((status, code, log)) => {
                    if let Some(line) = log {
                        tracing::info!("{line}");
                    }
                    err(status, code)
                }
                None => match (req.method, admin_path) {
                    (Method::Get, "orders") => list(db, req, who),
                    (Method::Post, "orders/status") => set_status(db, req, now, who),
                    _ => err(404, "bad_request"),
                },
            }
        } else if req.method == Method::Post && req.path == "/orders" {
            self.place(db, req, now)
        } else {
            err(404, "bad_request")
        };
        match reply {
            Ok((status, body)) => Answer::plain(status, body),
            Err(e) => {
                tracing::error!("orders: {e}");
                Answer::plain(500, error_body("server_error"))
            }
        }
    }

    /// `POST /orders`.
    fn place(&mut self, db: &Db, req: &Req, now: u64) -> Reply {
        let new = match validate(req.body) {
            Ok(o) => o,
            Err(field) => return Ok((400, json!({ "error": "invalid_order", "field": field }).to_string())),
        };
        let phone = log_phone(&new.customer.phone);
        let key = items_key(&new.lines);
        // A double tap (or a retry after a lost answer) gets the order it already placed.
        if let Some(first) = db.find_repeat_order(&new.customer.phone, &key, now.saturating_sub(REPEAT_WINDOW_MS))? {
            tracing::debug!("order {} repeated phone={phone}", first.order_id);
            return Ok((200, to_json(&first.placed())?));
        }
        if let Some(client) = req.client {
            if !self.limiter.allows(client, now) {
                // Debug only, like the game's /start: a script would flood the journal.
                tracing::debug!("order 429 rate_limited phone={phone} from {client}");
                return err(429, "rate_limited");
            }
        }
        let q = quote(&new.lines, &new.address.state);
        let items: Vec<Item> = new
            .lines
            .into_iter()
            .map(|l| Item {
                product_id: l.product_id,
                colour: l.colour,
                size: l.size,
                qty: l.qty,
                unit_price: q.unit_price,
                line_total: q.unit_price * l.qty,
            })
            .collect();
        let day = ist_day(now);
        let (customer, address, note) = (new.customer, new.address, new.note);
        let order = db.insert_order(&day, &key, |seq| Order {
            order_id: order_id(&day, seq),
            created_at: Iso(now),
            updated_at: Iso(now),
            status: Status::New,
            customer,
            address,
            items,
            note,
            unit_price: q.unit_price,
            total_qty: q.total_qty,
            subtotal: q.subtotal,
            delivery: q.delivery,
            total: q.total,
        })?;
        if let Some(client) = req.client {
            self.limiter.hit(client, now);
        }
        tracing::info!("order {} phone={phone} qty={} total={}", order.order_id, order.total_qty, order.total);
        Ok((201, to_json(&order.placed())?))
    }
}

#[derive(Serialize)]
struct OrderList {
    orders: Vec<Order>,
}

#[derive(Serialize)]
struct Changed {
    ok: bool,
    order: Order,
}

/// `GET /admin/orders[?status=…]`: every order, newest first.
fn list(db: &Db, req: &Req, who: &str) -> Reply {
    let wanted = req.query.iter().find(|(k, _)| k == "status").map(|(_, v)| v.trim()).filter(|v| !v.is_empty());
    let filter = match wanted {
        None => None,
        Some(s) => match Status::parse(s) {
            Some(st) => Some(st),
            None => return err(400, "bad_request"),
        },
    };
    let orders = db.list_orders(filter)?;
    let which = filter.map_or(String::new(), |s| format!(" {}", s.as_str()));
    tracing::info!("admin orders: {}{which} listed (from {who})", orders.len());
    Ok((200, to_json(&OrderList { orders })?))
}

/// `POST /admin/orders/status` `{orderId, status}`.
fn set_status(db: &Db, req: &Req, now: u64, who: &str) -> Reply {
    let Some(status) = req.body.get("status").and_then(Value::as_str).and_then(Status::parse) else {
        return err(400, "bad_request");
    };
    let id = req.body.get("orderId").and_then(Value::as_str).map(str::trim).unwrap_or_default();
    let Some((old, order)) = db.set_order_status(id, status, now)? else {
        return err(404, "not_found");
    };
    tracing::info!("admin order {id}: {} -> {} (from {who})", old.as_str(), status.as_str());
    Ok((200, to_json(&Changed { ok: true, order })?))
}

#[cfg(test)]
mod tests;
