# Wedding word hunt — API contract

The Rust Worker (this folder) serves the game under `/api/wedding/*`. The same Worker serves the
shop (static files in `../dist`); only `/api/*` runs Rust. TypeScript types for every shape below are in
`../src/lib/wedding-api.ts` — keep the two in step.

All bodies are JSON. Every response has `Cache-Control: no-store`. Errors use an HTTP status plus
`{"error": "<code>", ...extra}`. Error codes: `bad_request`, `invalid_name`, `invalid_phone`,
`not_open`, `no_session`, `already_started`, `already_finished`, `game_ended`, `rate_limited`, `unauthorized`,
`admin_disabled`, `upgrade_required`, `too_many_viewers`, `confirm_required` (EC2 server only, see
"Game controls"), `invalid_order` and `not_found` (EC2 server only, see "Orders"), `server_error` (500,
anything unexpected, e.g. a storage failure; safe to retry).
Clients should treat an unknown code as a generic error.

## Configuration (wrangler.jsonc `vars`, secret via `wrangler secret put`)

| Name          | Example                       | Meaning                                                    |
| ------------- | ----------------------------- | ---------------------------------------------------------- |
| `EVENT_START` | `2026-12-12T06:00:00+05:30`   | Game opens (also when the shop pop-up appears)             |
| `EVENT_END`   | `2026-12-12T23:59:59+05:30`   | Game closes; finishes after this don't count               |
| `RESULTS_AT`  | `2026-12-13T18:00:00+05:30`   | Ranks become public. Missing/invalid → `EVENT_END`         |
| `COUPLE`      | `Vikash & Hasika`             | Shown in /status                                           |
| `ADMIN_KEY`   | secret                        | Organiser key; unset = admin + test mode off. Trimmed      |

`phase` = `before` if now < start, `open` if start ≤ now ≤ end, `closed` after end.
`resultsOut` = now ≥ `RESULTS_AT`. **Results hidden** = phase `closed` and not `resultsOut`: in that
gap the public sees no ranks or prizes (organisers check finishes first). Nothing is hidden while
open, and nothing at all if `RESULTS_AT` ≤ `EVENT_END`. Admin endpoints are never hidden.

## Prizes

Three prizes, fastest real (non-test, non-disqualified) finishers:
rank 1 = 10000, rank 2 = 5000, rank 3 = 3000 (rupees). Ranking: `durationMs` ascending, ties broken by
earlier `finishedAt`, then by phone (so the order is always the same). `durationMs = finishedAt −
startedAt`, both **server** clock (ms). `startedAt` is when the server created the game, so it
includes the time the `/start` answer takes to reach the phone (the same for everyone on the same
network; treat sub-second differences as near-ties when judging).

## Endpoints

### `GET /api/wedding/status` → `WeddingStatus`
`{ phase, startsAt, endsAt, resultsAt, resultsOut, now, couple, prizes: [{rank, amount}], players,
finished }`. `startsAt`/`endsAt`/`resultsAt` echo the configured strings. `players` counts real games
(incl. ended ones), `finished` real finishers that are not disqualified (= the length of the ranked
list; the same in `/leaderboard` and `/live`). Called by the shop pop-up on page
load, so it is cheap.

### `POST /api/wedding/start` body `{ name, phone }`
- `name`: trim, collapse inner whitespace, strip control characters, invisible formatting characters
  (zero-width, variation selectors, blank braille, tag characters, …) and `<>`; 1–40 characters
  (Unicode chars, Tamil allowed) → else `400 invalid_name`.
- `phone`: remove spaces/dashes/brackets, then `+91`, a leading `91` on 12 digits, or a leading `0` on
  11 digits; must be `^[6-9]\d{9}$` → else `400 invalid_phone`.
- **Test mode**: header `X-Admin-Key` equal to `ADMIN_KEY` (constant-time compare) → allowed in any
  phase, the player is stored separately as a test player (does not use up the real play for that
  phone, never ranks). A wrong or missing key just means a normal play.
- Then, for that phone (real or test game, by mode):
  - finished → `200 { status: "finished", result }`; ended → `200 { status: "ended", result }`.
    **Any phase**, so a guest can look up their result later from another device. A lookup by phone
    carries `claimCode: null` (and no rank/prize while results are hidden).
  - real game still playing, open → `409 { error: "already_started" }` (no session, no id): a phone
    number is not enough to take over a game in progress. The device that started it continues with
    `GET /session?id`. Test game still playing → `200 { status: "playing", session }` (the organiser
    resumes: same puzzle, same `startedAt`, the timer did not stop). Still playing but not open →
    `403 { error: "not_open", phase }`.
  - no game: open (or test) → create it (new puzzle, `startedAt` = now) → `200 { status: "playing",
    session }`; not open → `403 { error: "not_open", phase }`.
- **Rate limit**: 1500 valid starts (valid name and phone: new games, resumes, lookups, 403s and 409s
  all count; `400`s do not) per network in any 10 minutes → `429 rate_limited`. Network = the
  `CF-Connecting-IP` IPv4 address, or its /64 for IPv6. The whole allowance can be used at once and one
  start comes back every 400 ms. Organiser (valid key) starts are not counted; no other endpoint is
  limited. Why so high: hall Wi-Fi and mobile carrier NAT can put the whole wedding behind one
  address, and ~1,000 guests each starting and looking up a result or two stays below 1500, so a real
  guest never hits it. It only stops a script hammering `/start` (filling storage, using up phone
  numbers, looking up results by phone).

`Session` = `{ id, name, size, grid: string[][], words: string[], found: FoundWord[], startedAt,
serverNow, test }`. `id` is 32 random hex chars (crypto). **Never** send word positions.

### `GET /api/wedding/session?id=<sessionId>`
`200 { status: "playing", session }`, `200 { status: "finished" | "ended", result }`, or
`404 no_session`. Tied to the session id, so `result.claimCode` is included. Any phase.

### `POST /api/wedding/found` body `{ sessionId, word, start: [r, c], end: [r, c] }`
- Unknown session → `404 no_session`. Already finished → `409 { error: "already_finished", result }`.
  Ended → `409 { error: "game_ended", result }`.
- Normal (non-test) play outside the open phase → `403 { error: "not_open", phase }`.
- `word` must be one of the session's words, cells in bounds, `start`→`end` a straight line in one of
  the 8 directions, and the letters along it (in either direction) must equal the word's letters
  exactly → else `200 { ok: false, error: "not_a_match" }`. Already found → `200 { ok: false, error:
  "already_found" }`. Any occurrence that spells the word counts (not only where it was placed).
- Stored oriented so `start` is the word's first letter. The server also stores when each word was
  accepted (for the admin list).
- Not the last word → `200 { ok: true, finished: false, found }`.
- Last word → set `finishedAt` = now → `200 { ok: true, finished: true, found, result }`.

### `POST /api/wedding/end` body `{ sessionId }` — give up
- Unknown session → `404 no_session`. Finished → `409 { error: "already_finished", result }`.
- Already ended → `200 { status: "ended", result }` (idempotent, `endedAt` unchanged).
- Otherwise set `endedAt` = now → `200 { status: "ended", result }`.
- Any phase, test games too; not rate limited. Ending is final: it uses up the real play for that
  phone (a test game's end does not touch the real play), the game never ranks, `/found` answers
  `409 game_ended`, `/start` and `/session` answer `200 { status: "ended", result }`. It does not
  change the public board.

`Result` = `{ name, phoneMasked, durationMs, finishedAt, endedAt, rank, prize, claimCode, test,
disqualified, foundCount, wordCount }`.
- Finished: `durationMs`, `finishedAt` set, `endedAt` null. Ended: `endedAt` set; `durationMs`,
  `finishedAt`, `rank`, `prize` null.
- `rank` is the current rank among real finishers (null for test/disqualified/ended, and while results
  are hidden), `prize` the amount for that rank or null.
- `claimCode` (`string | null`): 6 characters from `ACDFGHJKMNPQRTUVWXY34679` (no E, B, I, L, O, S, Z,
  0, 1, 2, 5, 8: so Excel never reads a code as a number and similar-looking characters are left out),
  always at least one letter, unique per player. Only in responses tied to the session id
  (`/session`, `/found`, `/end`, and the 409s); `null` on `/start` lookups by phone.
- `foundCount` / `wordCount` (8): words found.
- `phoneMasked`: first 2 + `••••••` + last 2 digits, e.g. `98••••••10`.

### `GET /api/wedding/leaderboard?limit=N` → `{ phase, players, finished, resultsAt, resultsOut, entries }`
Top `N` (default 10, 1–100; anything unreadable → 10) real, non-disqualified finishers: `{ rank, name,
phoneMasked, durationMs, finishedAt, prize }`. While results are hidden `entries` is `[]` (counts are
still given). Prefer `/live` for screens that stay open.

### `GET /api/wedding/live` — live board (WebSocket)
- Without `Upgrade: websocket` → `426 upgrade_required`. More than 2000 viewers → `503
  too_many_viewers` (before upgrading). Any phase, no auth.
- Server → client, text JSON: `{ type: "board", phase, players, finished, resultsAt, resultsOut,
  entries: [{ rank, name, durationMs }], at }`: top 100, same order and ranks as `/leaderboard`, but
  only rank, name and duration. While results are hidden `entries` is `[]`.
- Sent on connect, then whenever the public ranking changes: a real finish, a disqualify or undo, and
  at `EVENT_START`, `EVENT_END` and `RESULTS_AT`. Not for test games, `/end` or clear-tests (so
  `players` may lag until the next push). Changes are sent ~400 ms later, several at once together;
  every viewer gets the same text.
- Client → server: `"ping"` → `"pong"` (answered by the runtime; keep-alive). Anything else is
  ignored; a message over 1 KB closes the socket with 1009.

### Admin — header `X-Admin-Key` required
`ADMIN_KEY` unset/empty → `503 admin_disabled`; missing or wrong key → `401 unauthorized`. After 20
wrong keys from one network in 10 minutes, that network gets `429 rate_limited` on admin endpoints (the
key is not even checked; one more try every 30 s), and its `X-Admin-Key` is ignored on `/start`.
- `GET /api/wedding/admin/players` → `{ entries: AdminPlayer[] }` — every player incl. tests: real
  finishers by rank, then the other real players (playing, ended, disqualified) by `startedAt`, then
  tests by `startedAt`. `AdminPlayer` = `{ rank, name, phone, startedAt, finishedAt, endedAt,
  durationMs, foundCount, wordCount, claimCode, test, disqualified, suspicious, findMs }`.
  `findMs`: ms after the start when each found word was accepted. `suspicious` = finished in under
  20 000 ms, or the median gap between consecutive finds (at least 3 gaps) is under 1 000 ms (a human
  needs a few seconds per word; check these before paying).
- `POST /api/wedding/admin/clear-tests` → `{ removed }`.
- `POST /api/wedding/admin/disqualify` body `{ phone, disqualified }` → `{ ok: true }` or
  `404 no_session`. Works in every phase, also while results are hidden.

### Game controls — EC2 server (backend/server) only; the Cloudflare Worker doesn't implement these
The Worker answers both endpoints below with `404` (unknown path) and sends no `mode` field anywhere.
Clients treat a missing `mode` or that 404 as "this server doesn't support game controls".
- **`mode`** = `"auto"` (follow the schedule: `EVENT_START` / `EVENT_END`), `"open"` (open now, whatever
  the time) or `"closed"` (closed now; ranks stay hidden until `RESULTS_AT`, as after a normal close).
  Added to `GET /status`, `GET /leaderboard`, the `/live` board and `GET /admin/players`
  (`{ mode, entries }`). **`phase` is the truth**: `startsAt`/`endsAt` stay the scheduled times, so with
  a manual mode they may disagree with `phase`. A mode change that changes `phase` is pushed on `/live`.
- `POST /api/wedding/admin/mode` (admin key) body `{ "mode": "auto" | "open" | "closed" }` → `200` with
  the same body as `GET /status`, plus `mode`. Another value → `400 bad_request`.
- `POST /api/wedding/admin/reset` (admin key) body `{ "confirm": "RESET" }`: the server first saves a
  backup copy of the database, then deletes **every** player (real and test) with their results. The
  mode is kept. → `200 { ok: true, players: <real deleted>, tests: <test deleted>, backup:
  "before-reset-20261211T101500Z.db" }`. Without the exact confirm → `400 { error: "confirm_required" }`.
  Shop orders are **not** touched (see "Orders"); the backup copy has them too.
- The usual admin errors apply (`401 unauthorized`, `429 rate_limited`, `503 admin_disabled`).

### Orders (EC2 server only)
Cash-on-delivery orders for the zhimart.in blazer (product ids `bz-001`…`bz-012`, one colour each).
backend/server only; the Cloudflare Worker answers these paths with `404` (unknown path). The server
computes every amount itself: any price, total or status a client sends is ignored.
- **Price**: ₹2,000 per blazer, or ₹1,500 per blazer when the order has 5 or more blazers in total
  (any mix of colours and sizes). `unitPrice` is the same for every line of an order.
- **Delivery**: free when `address.state` is "Tamil Nadu" (any letter case, spaces around it or extra
  spaces inside it ignored; "TamilNadu" or "TN" don't count), otherwise ₹40 per order.
- `subtotal = unitPrice × totalQty`, `total = subtotal + delivery`. All amounts are whole rupees.

#### `POST /api/wedding/orders` (public; CORS for `ALLOWED_ORIGINS` like every endpoint)
Body (up to 16 KB for this path):
```json
{
  "customer": { "name": "Arun Kumar", "phone": "9876543210", "email": "" },
  "address": { "line1": "12, 3rd Street", "line2": "", "landmark": "", "city": "Coimbatore", "state": "Tamil Nadu", "pincode": "641015" },
  "items": [ { "productId": "bz-001", "colour": "Navy", "size": "40", "qty": 2 } ],
  "note": ""
}
```
Every text is trimmed (control characters become spaces; newlines are kept). Lengths are in
characters (Unicode scalar values). A missing or `null` optional field is `""`.
- `customer.name`: the game's name rules (collapse inner whitespace, drop control/invisible characters
  and `<>`), 1–60 characters.
- `customer.phone`: the game's phone rules (`+91`, a leading `91` on 12 digits or a leading `0` on 11
  digits, spaces/dashes/brackets are removed); must end up as 10 digits starting 6–9. Stored as the 10
  digits. A JSON number is accepted.
- `customer.email`: optional; at most 100 characters, no spaces, one `@` with text on both sides.
- `address.line1` 1–200, `address.line2` and `address.landmark` 0–200, `address.city` 1–60,
  `address.state` 1–40 characters.
- `address.pincode`: exactly 6 digits, not starting with 0 (a JSON number is accepted).
- `items`: 1–20 lines; each `productId` matches `^bz-\d{3}$`, `colour` 1–30 and `size` 1–10 characters
  (a number is accepted for `size`), `qty` a JSON integer 1–10. Total qty ≤ 100.
- `note`: optional, at most 300 characters.

Answers:
- Invalid → `400 { "error": "invalid_order", "field": "<path>" }`, the first bad field in the order
  above: `customer.name`, `customer.phone`, `customer.email`, `address.line1` … `address.pincode`,
  `items` (missing, not a list, 0 or over 20 lines, or total qty over 100), `items[<i>].productId`,
  `items[<i>].colour`, `items[<i>].size`, `items[<i>].qty`, `note`. Over 16 KB, bad JSON or not a JSON
  object → `400 bad_request` (see "Limits").
- **Double tap**: the same phone with the same item set (same product/colour/size/qty in any line order;
  identical lines count together) within 2 minutes of an order → `200` with **that** order (same body as
  below, `status` as it is now). Nothing new is stored. Address and note don't matter for this check.
- **Rate limit**: at most 20 new orders per network (IPv4 address or IPv6 /64, as for `/start`) in any
  10 minutes (a sliding window: each order frees its slot 10 minutes after it was placed) → `429 {
  "error": "rate_limited" }`. Invalid bodies and double taps don't count, and a double tap still gets
  its `200` at the limit.
- New order → `201`:
  ```json
  {"orderId":"ZM-261211-007","createdAt":"2026-12-11T10:15:00.123Z","unitPrice":1500,"totalQty":5,"subtotal":7500,"delivery":0,"total":7500,"status":"new"}
  ```
  `orderId` = `ZM-` + the India (IST) date as `YYMMDD` + `-` + the order's number within that IST day,
  from `001` (3 digits, then 4 after `999`). `createdAt` is the server clock in UTC (RFC 3339, ms).
- The server logs one line per new order: order id, masked phone, total qty and total.

`Order` (admin) = `{ orderId, createdAt, updatedAt, status, customer: { name, phone, email }, address: {
line1, line2, landmark, city, state, pincode }, items: [{ productId, colour, size, qty, unitPrice,
lineTotal }], note, unitPrice, totalQty, subtotal, delivery, total }`, with the full phone and the
cleaned values as stored. `status` is `"new"`, `"confirmed"`, `"shipped"`, `"delivered"` or
`"cancelled"`; `updatedAt` = `createdAt` until the status first changes. `lineTotal = unitPrice × qty`.

#### `GET /api/wedding/admin/orders[?status=<status>]` (admin key)
→ `200 { "orders": Order[] }`, newest first. `?status=new` (etc.) lists only that status; an empty
value lists all; an unknown value → `400 bad_request`.

#### `POST /api/wedding/admin/orders/status` (admin key) body `{ "orderId": "ZM-…", "status": "confirmed" }`
→ `200 { "ok": true, "order": Order }` (as now stored). Any status may follow any other; setting the
current status again changes nothing (`updatedAt` too). A status that isn't one of the five (exact,
lowercase) → `400 { "error": "bad_request" }` (checked first); an unknown or missing `orderId` →
`404 { "error": "not_found" }`.

The usual admin errors apply (`401 unauthorized`, `429 rate_limited`, `503 admin_disabled`). Other
methods on these paths → `404 bad_request`.

Storage: table `orders` in the game's SQLite file (schema version 3; a version-2 file gets the table
added in place at startup, nothing else changes), items as JSON. Written and fsynced before the answer,
so orders survive restarts and are in every backup and `before-reset-*.db` copy; `/admin/reset` deletes
players only. An older server build refuses to open a version-3 file.

### Limits
Request bodies over 8 KB (16 KB for `POST /orders` on the EC2 server) (by `Content-Length`, or counted
while reading a body without one) → `400 bad_request`. A POST body must be a JSON object (empty = `{}`); bad JSON, another JSON type or
nesting deeper than 128 → `400 bad_request`. Unknown paths/methods → `404 bad_request`.

## Puzzle rules (backend/game crate)

- Words come from `data/zhi-words.json` (100 Tamil words containing ழி; `letters` = one grid box each).
- Grid 10 × 10. 8 words per puzzle: 3 of 4 letters, 3 of 5, 1 of 6, 1 of 7–8, all different, and no
  chosen word's letters appear inside another chosen word's letters.
- Directions, forward only: → (0,1), ↓ (1,0), ↘ (1,1), ↗ (−1,1). Words may cross only on equal letters.
- Empty boxes get random letters drawn with the frequency of letters across the whole dataset (so ழி
  shows up often as a decoy).
- Every guest gets their own random puzzle of the same shape.

## Storage

One Durable Object (`WeddingGame`, SQLite-backed class, a single instance named `main`) owns all game
state, so "one play per phone" and ranking are exact. Keys, one JSON string each:
- `p:<phone>` real player, `t:<phone>` test player: the full record: puzzle (grid, words,
  **placements — never sent to clients**), found words and when each was accepted,
  `startedAt`/`finishedAt`/`endedAt` (ms), claim code, session id, `test`, `disqualified`.
- `m:p:<phone>` / `m:t:<phone>`: a ~180-byte summary (no puzzle). Waking the object lists only these;
  a full record is read when a request needs it and then kept in memory.

A player's two records are written together in one `put` (atomic) and deleted together. Records from
builds before the summaries existed (`p:` + `s:<sessionId>` keys) are not read; there was no live
data to migrate.
