//! Order tests against a real SQLite file: prices, validation, numbering, double taps, the rate
//! limit, the admin endpoints, the game's reset, the v2 → v3 migration and a restart.

use super::*;
use crate::config::{GameConfig, ServerConfig};
use crate::game::{Admin, Game};
use crate::util::parse_date_ms;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

fn temp_db(name: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "zhi-orders-test-{}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst),
        name
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("wedding.db")
}

fn cfg() -> GameConfig {
    let (c, issues) = ServerConfig::from_env(|k| (k == "ADMIN_KEY").then(|| "dev-key-0123456789ab".to_string()));
    assert!(issues.is_empty());
    c.game
}

fn at(s: &str) -> u64 {
    parse_date_ms(s).unwrap()
}

struct T {
    game: Game,
    now: u64,
    client: &'static str,
    phones: u32,
}

impl T {
    fn open(path: &Path, now: u64) -> T {
        T { game: Game::open(cfg(), path).unwrap(), now, client: "203.0.113.1", phones: 0 }
    }

    fn call(&mut self, method: Method, path_and_query: &str, body: Value, admin: Admin) -> (u16, Value) {
        let (path, query) = path_and_query.split_once('?').unwrap_or((path_and_query, ""));
        let query: Vec<(String, String)> =
            query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        let req = Req { method, path, admin, client: Some(self.client), body: &body, query: &query };
        let a = self.game.handle(&req, self.now);
        if owns(path) {
            assert_eq!((a.push, a.mode, a.reset), (crate::game::Push::None, None, false), "orders never touch the game");
        }
        (a.status, serde_json::from_str(&a.body).unwrap())
    }

    fn order(&mut self, body: Value) -> (u16, Value) {
        self.call(Method::Post, "/orders", body, Admin::Absent)
    }

    /// A new order (fresh phone), which must be accepted. Returns its id.
    fn place(&mut self) -> String {
        self.phones += 1;
        let (s, r) = self.order(body(&format!("90000{:05}", self.phones)));
        assert_eq!(s, 201, "{r}");
        r["orderId"].as_str().unwrap().to_string()
    }

    fn list(&mut self, query: &str) -> (u16, Value) {
        self.call(Method::Get, &format!("/admin/orders{query}"), Value::Null, Admin::Valid)
    }

    fn ids(&mut self, query: &str) -> Vec<String> {
        let (s, l) = self.list(query);
        assert_eq!(s, 200, "{l}");
        l["orders"].as_array().unwrap().iter().map(|o| o["orderId"].as_str().unwrap().to_string()).collect()
    }

    fn set_status(&mut self, order_id: &str, status: Value) -> (u16, Value) {
        self.call(Method::Post, "/admin/orders/status", json!({ "orderId": order_id, "status": status }), Admin::Valid)
    }
}

/// The contract's example body, with this phone.
fn body(phone: &str) -> Value {
    json!({
        "customer": { "name": "Arun Kumar", "phone": phone, "email": "" },
        "address": { "line1": "12, 3rd Street", "line2": "", "landmark": "", "city": "Coimbatore", "state": "Tamil Nadu", "pincode": "641015" },
        "items": [ { "productId": "bz-001", "colour": "Navy", "size": "40", "qty": 2 } ],
        "note": ""
    })
}

fn items(lines: &[(&str, &str, &str, u64)]) -> Value {
    Value::Array(lines.iter().map(|(p, c, s, q)| json!({ "productId": p, "colour": c, "size": s, "qty": q })).collect())
}

/// `v` with the value at JSON pointer `at` set (an object key may be new).
fn set(mut v: Value, at: &str, new: Value) -> Value {
    let (parent, key) = at.rsplit_once('/').unwrap();
    match v.pointer_mut(parent).unwrap() {
        Value::Object(m) => {
            m.insert(key.to_string(), new);
        }
        Value::Array(a) => a[key.parse::<usize>().unwrap()] = new,
        other => panic!("{other}"),
    }
    v
}

fn remove(mut v: Value, at: &str) -> Value {
    let (parent, key) = at.rsplit_once('/').unwrap();
    v.pointer_mut(parent).unwrap().as_object_mut().unwrap().remove(key).unwrap();
    v
}

#[test]
fn prices_and_delivery_are_the_servers() {
    assert_eq!([1, 4, 5, 6, 100].map(unit_price), [2000, 2000, 1500, 1500, 1500]);
    for s in ["Tamil Nadu", "tamil nadu", "TAMIL NADU", "tAmIl nAdU", "  Tamil Nadu  ", "Tamil   Nadu", "\ttamil nadu\n"] {
        assert_eq!(delivery_fee(s), 0, "{s:?}");
    }
    for s in ["Kerala", "Karnataka", "Puducherry", "TamilNadu", "Tamil", "Nadu", "Tamil Nadu India", "Tamil-Nadu", ""] {
        assert_eq!(delivery_fee(s), 40, "{s:?}");
    }

    let path = temp_db("prices");
    let mut t = T::open(&path, at("2026-12-11T15:30:00+05:30"));
    let four_colours = [("bz-001", "Navy", "40", 1), ("bz-002", "Black", "42", 1), ("bz-003", "Grey", "38", 1), ("bz-004", "Maroon", "44", 1)];
    let mixed_five = [("bz-001", "Navy", "40", 2), ("bz-005", "Black", "42", 1), ("bz-009", "Grey", "38", 2)];
    let cases = [
        // (items, state, unitPrice, totalQty, subtotal, delivery, total)
        (items(&[("bz-001", "Navy", "40", 4)]), "Tamil Nadu", 2000, 4, 8000, 0, 8000),
        (items(&four_colours), "Kerala", 2000, 4, 8000, 40, 8040),
        (items(&[("bz-001", "Navy", "40", 5)]), "tamil nadu", 1500, 5, 7500, 0, 7500),
        (items(&mixed_five), " Karnataka ", 1500, 5, 7500, 40, 7540),
        (items(&mixed_five), "  TAMIL  NADU ", 1500, 5, 7500, 0, 7500),
        (items(&[("bz-012", "Olive", "46", 10); 10]), "Goa", 1500, 100, 150_000, 40, 150_040),
    ];
    for (i, (lines, state, unit, qty, subtotal, delivery, total)) in cases.into_iter().enumerate() {
        let mut b = body(&format!("98765432{i:02}"));
        b["items"] = lines;
        b["address"]["state"] = json!(state);
        let (s, r) = t.order(b);
        assert_eq!(s, 201, "{r}");
        let got = [&r["unitPrice"], &r["totalQty"], &r["subtotal"], &r["delivery"], &r["total"]].map(|v| v.as_u64().unwrap());
        assert_eq!(got, [unit, qty, subtotal, delivery, total], "case {i}: {r}");
    }

    // The exact answer for the first one.
    let (_, first) = t.list("");
    let first = first["orders"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(first["orderId"], "ZM-261211-001");

    // Whatever prices a client sends are ignored.
    let mut b = body("9000000001");
    b["address"]["state"] = json!("Kerala");
    b["items"][0]["unitPrice"] = json!(1);
    b["items"][0]["lineTotal"] = json!(1);
    for k in ["unitPrice", "subtotal", "delivery", "total", "totalQty", "status", "orderId"] {
        b[k] = json!(1);
    }
    let (s, r) = t.order(b);
    assert_eq!(
        (s, r),
        (
            201,
            json!({ "orderId": "ZM-261211-007", "createdAt": "2026-12-11T10:00:00.000Z", "unitPrice": 2000, "totalQty": 2,
                    "subtotal": 4000, "delivery": 40, "total": 4040, "status": "new" })
        )
    );

    // Each stored line carries the order's unit price and its own total.
    let (_, l) = t.list("");
    let mixed = l["orders"].as_array().unwrap().iter().find(|o| o["customer"]["phone"] == "9876543203").unwrap();
    assert_eq!(
        mixed["items"],
        json!([
            { "productId": "bz-001", "colour": "Navy", "size": "40", "qty": 2, "unitPrice": 1500, "lineTotal": 3000 },
            { "productId": "bz-005", "colour": "Black", "size": "42", "qty": 1, "unitPrice": 1500, "lineTotal": 1500 },
            { "productId": "bz-009", "colour": "Grey", "size": "38", "qty": 2, "unitPrice": 1500, "lineTotal": 3000 },
        ])
    );
}

#[test]
fn validation_names_the_first_bad_field() {
    let ok = body("9876543210");
    assert!(validate(&ok).is_ok());
    let a = |n: usize| "a".repeat(n);
    let mut cases: Vec<(&str, Value, &str)> = Vec::new();
    let mut bad = |at: &'static str, field: &'static str, values: Vec<Value>| {
        for v in values {
            cases.push((at, v, field));
        }
    };
    bad("/customer/name", "customer.name", vec![json!(""), json!("   "), json!("<>"), json!("\u{200B}\u{200D}\u{0007}"), json!(a(61)), json!(42), Value::Null, json!(["Arun"])]);
    bad("/customer/phone", "customer.phone", vec![json!("12345"), json!("5876543210"), json!("98765432101"), json!("98765abcde"), json!(""), json!(true), json!(5876543210u64)]);
    bad("/customer/email", "customer.email", vec![json!("arun"), json!("arun@"), json!("@example.com"), json!("arun kumar@example.com"), json!("a@b@c.com"), json!(format!("{}@example.com", a(89))), json!(5)]);
    bad("/address/line1", "address.line1", vec![json!(""), json!(" \t "), json!(a(201)), json!(12), Value::Null]);
    bad("/address/line2", "address.line2", vec![json!(a(201)), json!([])]);
    bad("/address/landmark", "address.landmark", vec![json!(a(201)), json!({})]);
    bad("/address/city", "address.city", vec![json!(""), json!(a(61))]);
    bad("/address/state", "address.state", vec![json!(""), json!(a(41))]);
    bad("/address/pincode", "address.pincode", vec![json!("041015"), json!("64101"), json!("6410155"), json!("64101a"), json!(""), json!("641 015"), json!(41015), json!(641015.5), json!("６４１０１５")]);
    let line = json!({ "productId": "bz-001", "colour": "Navy", "size": "40", "qty": 1 });
    bad("/items", "items", vec![json!([]), json!("bz-001"), json!({}), Value::Null, Value::Array(vec![line.clone(); 21])]);
    bad("/items/0", "items[0].productId", vec![json!("bz-001"), json!(null)]);
    bad("/items/0/productId", "items[0].productId", vec![json!("bz-01"), json!("BZ-001"), json!("bz-0001"), json!("xx-001"), json!("bz-00a"), json!("bz-٠٠١"), json!(1), Value::Null]);
    bad("/items/0/colour", "items[0].colour", vec![json!(""), json!(a(31)), json!(3)]);
    bad("/items/0/size", "items[0].size", vec![json!(""), json!(a(11)), json!(true)]);
    bad("/items/0/qty", "items[0].qty", vec![json!(0), json!(11), json!(1.5), json!("2"), json!(-1), Value::Null]);
    bad("/note", "note", vec![json!(a(301)), json!(5)]);
    for (at, v, field) in cases {
        let b = set(ok.clone(), at, v.clone());
        assert_eq!(validate(&b), Err(field.to_string()), "{at} = {v}");
    }
    for (at, field) in [
        ("/customer/name", "customer.name"),
        ("/customer/phone", "customer.phone"),
        ("/customer", "customer.name"),
        ("/address/line1", "address.line1"),
        ("/address/city", "address.city"),
        ("/address/state", "address.state"),
        ("/address/pincode", "address.pincode"),
        ("/address", "address.line1"),
        ("/items", "items"),
        ("/items/0/productId", "items[0].productId"),
        ("/items/0/colour", "items[0].colour"),
        ("/items/0/size", "items[0].size"),
        ("/items/0/qty", "items[0].qty"),
    ] {
        assert_eq!(validate(&remove(ok.clone(), at)), Err(field.to_string()), "without {at}");
    }
    // The index is the line's; the total is checked once every line is valid.
    let two = set(ok.clone(), "/items", json!([line, { "productId": "bz-002", "colour": "", "size": "40", "qty": 1 }]));
    assert_eq!(validate(&two), Err("items[1].colour".to_string()));
    let over = set(ok.clone(), "/items", items(&[("bz-001", "Navy", "40", 10); 11]));
    assert_eq!(validate(&over), Err("items".to_string()), "110 blazers");
    assert!(validate(&set(ok.clone(), "/items", items(&[("bz-001", "Navy", "40", 10); 10]))).is_ok(), "100 blazers");
    // The first bad field in the body's order.
    let two_bad = set(set(ok.clone(), "/address/pincode", json!("1")), "/customer/name", json!(""));
    assert_eq!(validate(&two_bad), Err("customer.name".to_string()));
    assert_eq!(validate(&json!({})), Err("customer.name".to_string()));

    // Accepted and cleaned.
    let b = json!({
        "customer": { "name": "  Arun \n  Kumar\u{200B} ", "phone": "+91 98765-43210", "email": "  arun@example.com " },
        "address": { "line1": " 12,\t3rd\u{0}Street ", "city": "Coimbatore", "state": " Tamil Nadu ", "pincode": 641015 },
        "items": [ { "productId": " bz-012 ", "colour": " Navy ", "size": 40, "qty": 10 } ],
        "note": " Call\r\nbefore coming ",
        "extra": "ignored"
    });
    let o = validate(&b).unwrap();
    assert_eq!(
        o,
        NewOrder {
            customer: Customer { name: "Arun Kumar".into(), phone: "9876543210".into(), email: "arun@example.com".into() },
            address: Address {
                line1: "12, 3rd Street".into(),
                line2: String::new(),
                landmark: String::new(),
                city: "Coimbatore".into(),
                state: "Tamil Nadu".into(),
                pincode: "641015".into()
            },
            lines: vec![Line { product_id: "bz-012".into(), colour: "Navy".into(), size: "40".into(), qty: 10 }],
            note: "Call\nbefore coming".into(),
        }
    );
    for phone in [json!("09876543210"), json!("919876543210"), json!(9876543210u64), json!(" 98765 43210 ")] {
        assert_eq!(validate(&set(ok.clone(), "/customer/phone", phone)).unwrap().customer.phone, "9876543210");
    }
    for name in [a(60), "அருண் குமார்".to_string(), "Arun\u{200D}Kumar".to_string()] {
        assert_eq!(validate(&set(ok.clone(), "/customer/name", json!(name))).unwrap().customer.name, name);
    }
    let edges = [
        ("/customer/email", json!(format!("{}@example.com", a(88)))),
        ("/customer/email", Value::Null),
        ("/address/line1", json!(a(200))),
        ("/address/line2", json!(a(200))),
        ("/address/landmark", json!(a(200))),
        ("/address/city", json!(a(60))),
        ("/address/state", json!(a(40))),
        ("/address/pincode", json!("999999")),
        ("/items/0/colour", json!(a(30))),
        ("/items/0/size", json!(a(10))),
        ("/items/0/qty", json!(1)),
        ("/note", json!(a(300))),
        ("/items", Value::Array(vec![line; 20])),
    ];
    for (at, v) in edges {
        assert!(validate(&set(ok.clone(), at, v.clone())).is_ok(), "{at} = {v}");
    }

    // Over the endpoint: 400 with the field, nothing stored, nothing counted.
    let path = temp_db("validation");
    let mut t = T::open(&path, at("2026-12-11T10:00:00Z"));
    for _ in 0..30 {
        let r = t.order(set(ok.clone(), "/address/pincode", json!("041015")));
        assert_eq!(r, (400, json!({ "error": "invalid_order", "field": "address.pincode" })));
    }
    assert_eq!(t.list(""), (200, json!({ "orders": [] })));
    assert_eq!(t.order(ok).0, 201, "invalid bodies do not use up the rate limit");
}

#[test]
fn order_ids_count_per_india_day() {
    assert_eq!([order_id("261211", 7), order_id("261211", 999), order_id("261211", 1000)], ["ZM-261211-007", "ZM-261211-999", "ZM-261211-1000"]);
    assert_eq!(ist_day(at("2026-12-11T23:59:59.999+05:30")), "261211");
    assert_eq!(ist_day(at("2026-12-12T00:00:00+05:30")), "261212");
    assert_eq!(ist_day(at("2026-12-12T05:29:00+05:30")), "261212", "the UTC date is still the 11th");
    assert_eq!(ist_day(at("2026-12-31T23:59:59.999+05:30")), "261231");
    assert_eq!(ist_day(at("2027-01-01T00:00:00+05:30")), "270101");

    let path = temp_db("ids");
    let mut t = T::open(&path, at("2026-12-11T23:59:58+05:30"));
    assert_eq!(t.place(), "ZM-261211-001");
    let (_, l) = t.list("");
    assert_eq!(l["orders"][0]["createdAt"], "2026-12-11T18:29:58.000Z", "createdAt is UTC");
    t.now = at("2026-12-11T23:59:59.999+05:30");
    assert_eq!(t.place(), "ZM-261211-002");
    t.now = at("2026-12-12T00:00:00+05:30");
    assert_eq!(t.place(), "ZM-261212-001", "a new India day starts again at 001");
    assert_eq!(t.place(), "ZM-261212-002");
    // After 999 the number gets a fourth digit.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("UPDATE orders SET day_seq = 999 WHERE order_id = 'ZM-261212-002'", []).unwrap();
    assert_eq!(t.place(), "ZM-261212-1000");
    assert_eq!(t.place(), "ZM-261212-1001");
    t.now = at("2026-12-12T05:31:00+05:30");
    assert_eq!(t.place(), "ZM-261212-1002", "UTC midnight (05:30 IST) changes nothing");
    t.now = at("2026-12-31T23:59:00+05:30");
    assert_eq!(t.place(), "ZM-261231-001");
    t.now = at("2027-01-01T00:00:01+05:30");
    assert_eq!(t.place(), "ZM-270101-001");
    let days: Vec<(String, i64)> = conn
        .prepare("SELECT ist_day, day_seq FROM orders ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let want = [("261211", 1), ("261211", 2), ("261212", 1), ("261212", 999), ("261212", 1000), ("261212", 1001), ("261212", 1002), ("261231", 1), ("270101", 1)];
    assert_eq!(days, want.map(|(d, n)| (d.to_string(), n)));
}

#[test]
fn a_double_tap_gets_the_first_order_back() {
    let path = temp_db("repeat");
    let t0 = at("2026-12-11T12:00:00+05:30");
    let mut t = T::open(&path, t0);
    let x = items(&[("bz-001", "Navy", "40", 2), ("bz-002", "Black", "42", 1)]);
    let x_again = items(&[("bz-002", "Black", "42", 1), ("bz-001", "Navy", "40", 1), ("bz-001", "Navy", "40", 1)]);
    let order = |phone: &str, lines: &Value| set(body(phone), "/items", lines.clone());

    let (s, first) = t.order(order("9876543210", &x));
    assert_eq!((s, first["orderId"].as_str()), (201, Some("ZM-261211-001")));
    // The same items in another order (lines split differently), another address and note: the
    // same order.
    t.now = t0 + 60_000;
    let mut again = order("+91 98765 43210", &x_again);
    again["address"]["city"] = json!("Chennai");
    again["note"] = json!("second tap");
    assert_eq!(t.order(again), (200, first.clone()));
    t.now = t0 + REPEAT_WINDOW_MS;
    assert_eq!(t.order(order("9876543210", &x)), (200, first.clone()), "2 minutes is still within");
    // Different items or another phone: new orders.
    let (s, more) = t.order(order("9876543210", &items(&[("bz-001", "Navy", "40", 3), ("bz-002", "Black", "42", 1)])));
    assert_eq!((s, more["orderId"].as_str()), (201, Some("ZM-261211-002")));
    let (s, other) = t.order(order("9123456780", &x));
    assert_eq!((s, other["orderId"].as_str()), (201, Some("ZM-261211-003")));
    // Past 2 minutes: a new order, and repeats now get that one.
    t.now = t0 + REPEAT_WINDOW_MS + 1;
    let (s, later) = t.order(order("9876543210", &x));
    assert_eq!((s, later["orderId"].as_str()), (201, Some("ZM-261211-004")));
    t.now += 1_000;
    assert_eq!(t.order(order("9876543210", &x)), (200, later.clone()));
    // The repeat answer shows the order's current status.
    assert_eq!(t.set_status("ZM-261211-004", json!("confirmed")).0, 200);
    let (s, r) = t.order(order("9876543210", &x));
    assert_eq!((s, r["orderId"].as_str(), r["status"].as_str()), (200, Some("ZM-261211-004"), Some("confirmed")));
    assert_eq!(t.ids("").len(), 4, "repeats are not stored");
}

#[test]
fn twenty_orders_per_network_in_any_ten_minutes() {
    let path = temp_db("rate");
    let t0 = at("2026-12-11T12:00:00+05:30");
    let mut t = T::open(&path, t0);
    t.client = "2405:201:e01a:b0c3::/64";
    for i in 0..20 {
        t.now = t0 + i * 1_000;
        t.place();
    }
    t.now = t0 + 20_000;
    assert_eq!(t.order(body("9111111111")), (429, json!({ "error": "rate_limited" })));
    // A double tap of the last order still gets it; invalid bodies are still 400.
    let last = format!("90000{:05}", 20);
    assert_eq!(t.order(body(&last)).0, 200);
    assert_eq!(t.order(json!({})).0, 400);
    // Other networks are separate.
    t.client = "198.51.100.7";
    t.place();
    t.client = "2405:201:e01a:b0c3::/64";
    t.now = t0 + ORDER_WINDOW_MS - 1;
    assert_eq!(t.order(body("9111111111")).0, 429, "still within 10 minutes of the first");
    t.now = t0 + ORDER_WINDOW_MS;
    assert_eq!(t.order(body("9111111111")).0, 201, "the first has left the window");
    assert_eq!(t.order(body("9222222222")).0, 429, "only one did");
    t.now = t0 + ORDER_WINDOW_MS + 1_000;
    assert_eq!(t.order(body("9222222222")).0, 201);
    assert_eq!(t.ids("").len(), 23, "refused orders are not stored");

    // Exactly 20 in every 10 minutes, also when spread out (the game's limiter would allow more).
    let mut l = WindowLimiter::new(20, ORDER_WINDOW_MS);
    let mut allowed = 0;
    for s in 0..1_200u64 {
        let now = s * 1_000;
        if l.allows("x", now) {
            l.hit("x", now);
            allowed += 1;
        }
    }
    assert_eq!(allowed, 40, "20 per 10 minutes over 20 minutes");
}

#[test]
fn admin_lists_and_changes_orders() {
    let path = temp_db("admin");
    let t0 = at("2026-12-11T09:00:00+05:30");
    let mut t = T::open(&path, t0);
    let full = json!({
        "customer": { "name": "Arun Kumar", "phone": "+91 98765 43210", "email": "arun@example.com" },
        "address": { "line1": "12, 3rd Street", "line2": "Gandhipuram", "landmark": "Near the bus stand", "city": "Coimbatore", "state": "Kerala", "pincode": "641015" },
        "items": [ { "productId": "bz-001", "colour": "Navy", "size": "40", "qty": 2 }, { "productId": "bz-007", "colour": "Black", "size": "42", "qty": 1 } ],
        "note": "Call before coming"
    });
    assert_eq!(t.order(full).0, 201);
    t.now += 60_000;
    let second = t.place();
    t.now += 60_000;
    let third = t.place();
    assert_eq!(t.ids(""), [third.as_str(), second.as_str(), "ZM-261211-001"], "newest first");

    let (_, l) = t.list("");
    assert_eq!(
        l["orders"][2],
        json!({
            "orderId": "ZM-261211-001",
            "createdAt": "2026-12-11T03:30:00.000Z",
            "updatedAt": "2026-12-11T03:30:00.000Z",
            "status": "new",
            "customer": { "name": "Arun Kumar", "phone": "9876543210", "email": "arun@example.com" },
            "address": { "line1": "12, 3rd Street", "line2": "Gandhipuram", "landmark": "Near the bus stand", "city": "Coimbatore", "state": "Kerala", "pincode": "641015" },
            "items": [
                { "productId": "bz-001", "colour": "Navy", "size": "40", "qty": 2, "unitPrice": 2000, "lineTotal": 4000 },
                { "productId": "bz-007", "colour": "Black", "size": "42", "qty": 1, "unitPrice": 2000, "lineTotal": 2000 }
            ],
            "note": "Call before coming",
            "unitPrice": 2000,
            "totalQty": 3,
            "subtotal": 6000,
            "delivery": 40,
            "total": 6040
        }),
        "every stored field, the full phone"
    );

    // Status changes.
    t.now += 5_000;
    let (s, r) = t.set_status(&second, json!("confirmed"));
    assert_eq!((s, r["ok"].clone()), (200, json!(true)));
    let changed = &r["order"];
    assert_eq!((changed["orderId"].as_str(), changed["status"].as_str()), (Some(second.as_str()), Some("confirmed")));
    assert_eq!(changed["createdAt"], "2026-12-11T03:31:00.000Z");
    assert_eq!(changed["updatedAt"], "2026-12-11T03:32:05.000Z");
    let (_, l) = t.list("");
    assert_eq!(&l["orders"][1], changed, "the answer is the order as now stored");
    // The same status again: nothing changes.
    t.now += 5_000;
    let (s, r) = t.set_status(&second, json!("confirmed"));
    assert_eq!((s, &r["order"]), (200, changed));
    for st in ["shipped", "delivered", "cancelled", "new", "confirmed"] {
        let (s, r) = t.set_status(&third, json!(st));
        assert_eq!((s, r["order"]["status"].as_str()), (200, Some(st)));
    }

    // Filter by status.
    assert_eq!(t.ids("?status=confirmed"), [third.as_str(), second.as_str()]);
    assert_eq!(t.ids("?status=new"), ["ZM-261211-001"]);
    assert!(t.ids("?status=shipped").is_empty());
    assert_eq!(t.ids("?status=").len(), 3, "empty = all");
    assert_eq!(t.list("?status=lost"), (400, json!({ "error": "bad_request" })));

    // Bad requests.
    for bad in [json!("Confirmed"), json!(""), json!(1), Value::Null, json!("lost")] {
        assert_eq!(t.set_status(&second, bad), (400, json!({ "error": "bad_request" })));
    }
    assert_eq!(t.set_status("ZM-000000-001", json!("shipped")), (404, json!({ "error": "not_found" })));
    let no_id = t.call(Method::Post, "/admin/orders/status", json!({ "status": "shipped" }), Admin::Valid);
    assert_eq!(no_id, (404, json!({ "error": "not_found" })));

    // The admin key, as for every admin endpoint.
    for (path, method) in [("/admin/orders", Method::Get), ("/admin/orders/status", Method::Post)] {
        let b = json!({ "orderId": second, "status": "shipped" });
        assert_eq!(t.call(method, path, b.clone(), Admin::Absent), (401, json!({ "error": "unauthorized" })));
        assert_eq!(t.call(method, path, b.clone(), Admin::Wrong), (401, json!({ "error": "unauthorized" })));
        assert_eq!(t.call(method, path, b.clone(), Admin::Blocked), (429, json!({ "error": "rate_limited" })));
        assert_eq!(t.call(method, path, b, Admin::Off), (503, json!({ "error": "admin_disabled" })));
    }
    assert_eq!(t.ids("?status=confirmed").len(), 2, "refused changes changed nothing");

    // Other methods and paths.
    let not_found = (404, json!({ "error": "bad_request" }));
    assert_eq!(t.call(Method::Post, "/admin/orders", json!({}), Admin::Valid), not_found);
    assert_eq!(t.call(Method::Get, "/admin/orders/status", Value::Null, Admin::Valid), not_found);
    assert_eq!(t.call(Method::Get, "/admin/orders/x", Value::Null, Admin::Valid), not_found);
    assert_eq!(t.call(Method::Get, "/orders", Value::Null, Admin::Absent), not_found);
    assert_eq!(t.call(Method::Other, "/orders", Value::Null, Admin::Absent), not_found);
    // The admin key changes nothing for placing an order.
    let (s, r) = t.call(Method::Post, "/orders", body("9333333333"), Admin::Valid);
    assert_eq!((s, r["status"].as_str()), (201, Some("new")));
}

#[test]
fn the_game_reset_keeps_every_order() {
    let path = temp_db("reset");
    let c = cfg();
    let mut t = T::open(&path, c.start_ms + 1_000);
    t.place();
    t.place();
    t.set_status("ZM-261212-001", json!("shipped"));
    let (s, _) = t.call(Method::Post, "/start", json!({ "name": "Asha", "phone": "9700000001" }), Admin::Absent);
    assert_eq!(s, 200);
    let (_, before) = t.list("");

    let (s, r) = t.call_reset();
    assert_eq!((s, r["players"].clone()), (200, json!(1)));
    assert_eq!(t.call(Method::Get, "/status", Value::Null, Admin::Absent).1["players"], 0, "the players are gone");
    assert_eq!(t.list(""), (200, before.clone()), "the orders are not");
    assert_eq!(t.place(), "ZM-261212-003", "numbering goes on");
    // The backup made by the reset has the orders too.
    let backup = path.parent().unwrap().join(r["backup"].as_str().unwrap());
    let old = rusqlite::Connection::open(backup).unwrap();
    let n: i64 = old.query_row("SELECT count(*) FROM orders", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 2);
}

impl T {
    /// `POST /admin/reset` (its answer asks for a live-board push, unlike every orders answer).
    fn call_reset(&mut self) -> (u16, Value) {
        let query = Vec::new();
        let b = json!({ "confirm": "RESET" });
        let req = Req { method: Method::Post, path: "/admin/reset", admin: Admin::Valid, client: Some(self.client), body: &b, query: &query };
        let a = self.game.handle(&req, self.now);
        (a.status, serde_json::from_str(&a.body).unwrap())
    }
}

#[test]
fn a_version_2_database_is_upgraded_in_place() {
    let path = temp_db("migrate");
    let c = cfg();
    // A v2 file: what this server wrote before orders (= today's schema without the orders table).
    {
        let mut t = T::open(&path, c.start_ms + 1_000);
        assert_eq!(t.call(Method::Post, "/start", json!({ "name": "Asha", "phone": "9700000001" }), Admin::Absent).0, 200);
        assert_eq!(t.call(Method::Post, "/admin/mode", json!({ "mode": "open" }), Admin::Valid).0, 200);
    }
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE orders; PRAGMA user_version = 2;").unwrap();
        let tables: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE name LIKE 'orders%'", [], |r| r.get(0)).unwrap();
        assert_eq!(tables, 0);
    }
    let version = |path: &Path| -> i64 {
        rusqlite::Connection::open(path).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap()
    };
    assert_eq!(version(&path), 2);

    let mut t = T::open(&path, c.start_ms + 2_000);
    assert_eq!(version(&path), 3);
    let (_, st) = t.call(Method::Get, "/status", Value::Null, Admin::Absent);
    assert_eq!((st["players"].clone(), st["mode"].as_str()), (json!(1), Some("open")), "players and mode kept");
    let (_, players) = t.call(Method::Get, "/admin/players", Value::Null, Admin::Valid);
    assert_eq!(players["entries"][0]["phone"], "9700000001");
    assert_eq!(t.list(""), (200, json!({ "orders": [] })));
    assert_eq!(t.place(), "ZM-261212-001");
    drop(t);

    // Opening a v3 file again changes nothing; a newer file is refused.
    let t = T::open(&path, c.start_ms + 3_000);
    assert_eq!(t.game.order_count(), Ok(1));
    drop(t);
    rusqlite::Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 4;").unwrap();
    let e = match Game::open(c, &path) {
        Ok(_) => panic!("a newer schema must be refused"),
        Err(e) => e,
    };
    assert!(e.contains("newer than this server"), "{e}");
}

#[test]
fn orders_survive_a_restart() {
    let path = temp_db("restart");
    let t0 = at("2026-12-11T20:00:00+05:30");
    let mut t = T::open(&path, t0);
    let first = t.place();
    t.now += 1_000;
    t.place();
    t.now += 1_000;
    t.set_status(&first, json!("delivered"));
    let (_, before) = t.list("");
    drop(t);

    let mut t = T::open(&path, t0 + 3_000);
    t.phones = 2;
    assert_eq!(t.list(""), (200, before));
    assert_eq!(t.place(), "ZM-261211-003", "numbering continues");
    // The double-tap check reads the stored orders too.
    let (s, r) = t.order(body("9000000001"));
    assert_eq!((s, r["orderId"].as_str(), r["status"].as_str()), (200, Some(first.as_str()), Some("delivered")));
    // Readable with sqlite3.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let rows: Vec<(String, String, String, i64)> = conn
        .prepare("SELECT order_id, status, phone, total FROM orders ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows[0], (first, "delivered".to_string(), "9000000001".to_string(), 4000));
    assert_eq!(rows.len(), 3);
}
