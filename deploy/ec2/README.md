# Wedding game API on AWS EC2 (Mumbai): owner runbook

The shop stays on Cloudflare. Only the game API (`/api/wedding/*`, with the live scoreboard WebSocket)
runs on one EC2 instance in **ap-south-1 (Mumbai)**, in Docker:

```
phone ──HTTPS/WSS──> caddy (ports 80/443, Let's Encrypt) ──> api:8080 (zhi-wedding-server, SQLite)
                                                             backup ──> deploy/ec2/backups/ every 10 min
```

- The database is the Docker volume `zhi-wedding_wedding-data` (`/data/wedding.db` inside the api).
- **Never run `docker compose down -v`, `docker volume rm` or `docker volume prune`, or
  `docker system prune --volumes`.** Each of them deletes the game's database.
- Every command below runs on the instance, from `~/leo/deploy/ec2`, unless it says otherwise.

## Checklist

1. Launch the instance, attach an Elastic IP, and set up the security group.
2. DNS: point `api.<your-domain>` at the Elastic IP, with Cloudflare's proxy set to DNS only (grey cloud).
3. Clone the repo, run `sudo bash install-docker.sh`, then log out and back in.
4. `cp .env.example .env` and fill in `API_DOMAIN`, `ADMIN_KEY` and `ALLOWED_ORIGINS`.
5. Run `docker compose up -d --build`. All services should be up and api healthy, and the `curl` checks
   should pass.
6. Cloudflare: set the build variable `VITE_API_BASE=https://api.<your-domain>` and redeploy the shop.
7. Test from a phone on mobile data. Do a full test run in admin test mode, then clear the tests.
8. Event day (Sat 12 Dec): watch the logs, and don't update or restart during the game.
9. Results (Sun 13 Dec, 18:00 IST): check the suspicious list, then pay the winners.
10. Afterwards: copy the database off the instance, take an EBS snapshot, then stop the instance.

## 1. Launch the instance

In the AWS console, switch the region to **Asia Pacific (Mumbai) ap-south-1**, then go to EC2 → Launch instance:

- **AMI:** Ubuntu Server 24.04 LTS, 64-bit (x86), from Canonical.
- **Type:** `t3.small` (2 vCPU, 2 GB).
- **Key pair:** create a new one (ED25519, .pem) and keep the file safe. Without it you can't log in.
- **Network:** the default VPC, with "Auto-assign public IP" on.
- **Storage:** 20 GiB, **gp3**.
- **Security group:** create a new one now, with these rules:

  | Type  | Port | Source              | Why                                     |
  | ----- | ---- | ------------------- | --------------------------------------- |
  | SSH   | 22   | **My IP** only      | your login                              |
  | HTTP  | 80   | Anywhere (0.0.0.0/0)| Let's Encrypt check, redirect to HTTPS  |
  | HTTPS | 443  | Anywhere (0.0.0.0/0)| the API and WebSockets                  |
  | Custom UDP | 443 | Anywhere      | HTTP/3 (optional, harmless)             |

  Open nothing else, and **never open 8080**: the API isn't even published on the host. The security
  group is the firewall. Docker ignores `ufw`, so don't rely on it.

After launch, go to EC2 → Elastic IPs → **Allocate**, then **Associate** it with the instance. The
address then survives stops and reboots. Log in with:
`ssh -i your-key.pem ubuntu@<ELASTIC-IP>`

**Why a t3.small is plenty:** 500 guests over a day make a few small JSON requests each, and at most
about 500 open WebSockets. Even if everyone starts in the same minute after the QR announcement, that
is around 100 requests a second. A Rust server with SQLite on local disk handles thousands. The server,
Caddy and 500 sockets use a few hundred MB of the 2 GB. The real limit is the guests' mobile network.

A **t3.micro** (1 GB) also works. `install-docker.sh` adds a 2 GB swapfile under 3 GB of RAM, so the
one-time Rust build still fits (it is just slower). It adds the swapfile on a t3.small too.

## 2. DNS

Create an **A record**: `api.<your-domain>` → the Elastic IP.

- **If the domain is on Cloudflare DNS, set the record to DNS only (grey cloud), not Proxied.** Caddy
  needs direct traffic to get its certificate, and the WebSockets then go straight to the server.
- Check it from the instance with `getent hosts api.<your-domain>`. It must print the Elastic IP before
  the first `docker compose up`.

**No domain?** Use `<ip-with-dashes>.sslip.io`, for example `13-233-10-20.sslip.io` for 13.233.10.20.
It needs no DNS record, and Let's Encrypt accepts it.

## 3. Install

```bash
# 1) Clone the (private) repo. Either log in with GitHub's CLI:
#      sudo apt-get install -y gh && gh auth login && gh repo clone humanityhubindia/leo-mart-backend ~/leo
#    or use a read-only deploy key: ssh-keygen -t ed25519 -f ~/.ssh/leo_deploy -N ''
#      add ~/.ssh/leo_deploy.pub in GitHub: repo -> Settings -> Deploy keys (leave "write" off), then:
#      git clone -c core.sshCommand="ssh -i ~/.ssh/leo_deploy" git@github.com:humanityhubindia/leo-mart-backend.git ~/leo
cd ~/leo/deploy/ec2

# 2) Docker, swap, clock check (safe to run again)
sudo bash install-docker.sh
exit          # log out and back in, so docker works without sudo
```

```bash
cd ~/leo/deploy/ec2
cp .env.example .env && chmod 600 .env
openssl rand -hex 24        # copy the output: this is your ADMIN_KEY
nano .env
```

In `.env`, set:

- `API_DOMAIN=api.<your-domain>`
- `ADMIN_KEY=` the random value. Keep it private: it opens `/wedding/admin`.
- `ALLOWED_ORIGINS=` **every exact origin the shop is opened on**, comma-separated, with no path and no
  trailing slash, e.g. `https://zhi-mart.in,https://www.zhi-mart.in`. Add the `workers.dev` address
  too if guests may use it. A missing origin means the game fails on that address.
- Leave the event times as they are, unless the plan changes.

Before starting, check the values:

```bash
grep -E '^(API_DOMAIN|ALLOWED_ORIGINS)=' .env
grep -q '^ADMIN_KEY=CHANGE_ME' .env && echo 'STOP: ADMIN_KEY is still CHANGE_ME'
```

Start:

```bash
docker compose up -d --build     # first build: about 5-10 minutes on a t3.small
docker compose ps                # api "healthy"; caddy and backup "running"
docker compose logs -f api       # Ctrl+C to stop watching
docker compose logs caddy | grep -i certificate   # "certificate obtained successfully"
```

From your laptop or phone:

```bash
curl https://api.<your-domain>/api/wedding/health    # {"ok":true}
curl https://api.<your-domain>/api/wedding/status    # phase, times, couple, prizes
# CORS for the shop's origin. The answer must include access-control-allow-origin: https://<shop-origin>
curl -si -X OPTIONS https://api.<your-domain>/api/wedding/start \
  -H 'Origin: https://<shop-origin>' -H 'Access-Control-Request-Method: POST' \
  -H 'Access-Control-Request-Headers: content-type' | grep -i '^access-control'
# WebSocket through Caddy: expect "HTTP/1.1 101 Switching Protocols" (then Ctrl+C)
curl -si -N --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
  -H 'Sec-WebSocket-Key: SGVsbG8sIHdvcmxkIQ==' -H 'Origin: https://<shop-origin>' \
  https://api.<your-domain>/api/wedding/live | head -n 1
```

## 4. Point the shop at the API

The shop reads the build-time variable `VITE_API_BASE` (see `.env.example` at the repo root). Set it
one of two ways:

- **Cloudflare dashboard:** Workers & Pages → **leo-mart** → Settings → Build → Variables and secrets
  → add `VITE_API_BASE` = `https://api.<your-domain>` (plain text, no trailing slash). Then redeploy:
  push a commit, or retry the latest build under Deployments.
- **Or commit a file** `.env.production` at the repo root containing
  `VITE_API_BASE=https://api.<your-domain>` and push to main. It is not a secret.

Then test **from a phone on mobile data, not Wi-Fi**:

- Open the shop. The wedding pop-up/countdown should show the right times.
- Open `/score`. It should say it is live (that is the WebSocket).
- In the browser's dev tools on a laptop (Network tab), the calls should go to `api.<your-domain>`.

## 5. Test run (before Saturday 06:00 IST)

1. On the shop, open `/wedding/admin` and enter the `ADMIN_KEY`.
2. Start a game in **test mode** and play it to the end. It appears in the admin list as a test and
   never ranks.
3. While a test game is open, run `docker compose restart api`. The game should carry on and `/score`
   should reconnect within seconds.
4. Check that backups appear and contain your test game:

   ```bash
   sudo ls -lt backups | head -3
   sudo sqlite3 "backups/$(sudo ls -1t backups | head -n 1)" "SELECT name, finished_at IS NOT NULL AS finished FROM test_players;"
   ```

5. In admin, click **Clear tests**.

## 6. Event day (Saturday 12 Dec, 06:00–23:59 IST)

Don't update or restart anything during the game unless something is broken. The server times each
play from its start, so downtime adds to the time of anyone mid-game.

```bash
docker compose ps                         # is everything up?
docker compose logs -f --tail=100 api     # the server's log
docker compose logs -f --tail=50 caddy    # access log (JSON, one line per request)
docker stats                              # CPU / memory per container
htop                                      # the whole machine (q to quit)
df -h /                                   # disk space
sudo ls -lt backups | head -3             # newest backups (every 10 min)
```

**Live numbers, from the database (read-only).** The `/wedding/admin` page shows the same data and is
the main tool. These are backups for a terminal:

```bash
q() { docker compose exec -T api sqlite3 -readonly -header -column /data/wedding.db "$1"; }

# Players: started / finished / playing now / gave up / disqualified (real games only; tests are separate)
q "SELECT COUNT(*) AS players, SUM(finished_at IS NOT NULL) AS finished, SUM(finished_at IS NULL AND ended_at IS NULL) AS playing, SUM(ended_at IS NOT NULL) AS gave_up, SUM(disqualified) AS disqualified FROM players;"

# Top 3, in prize order (the same ranking as the site), with a masked phone
q "SELECT rank, prize, name, substr(phone,1,2)||'******'||substr(phone,-2) AS phone, seconds, finished_ist FROM ranking LIMIT 3;"

# For paying: full phone and claim code (the winner shows you the claim code)
q "SELECT rank, prize, name, phone, claim_code, seconds FROM ranking LIMIT 3;"

# Suspicious finishes, the same rule as the admin page: under 20 s in total, or a median gap
# between words under 1 s. Check these in person before paying.
q "WITH f AS (SELECT p.phone, j.key AS i, j.value AS t FROM players p, json_each(p.found_at) j WHERE p.finished_at IS NOT NULL), g AS (SELECT phone, abs(t - lag(t) OVER (PARTITION BY phone ORDER BY i)) AS gap FROM f), m AS (SELECT phone, gap, row_number() OVER (PARTITION BY phone ORDER BY gap) AS k, count(*) OVER (PARTITION BY phone) AS n FROM g WHERE gap IS NOT NULL) SELECT p.name, p.phone, printf('%.1f', p.duration_ms/1000.0) AS seconds, m.gap AS median_gap_ms, p.disqualified AS dq FROM players p LEFT JOIN m ON m.phone = p.phone AND m.k = m.n/2 + 1 WHERE p.finished_at IS NOT NULL AND (p.duration_ms < 20000 OR (m.n >= 3 AND m.gap < 1000)) ORDER BY p.duration_ms;"

# Still playing (started, not finished, not given up)
q "SELECT name, substr(phone,1,2)||'******'||substr(phone,-2) AS phone, found_count||'/'||word_count AS found, strftime('%H:%M:%S', started_at/1000.0, 'unixepoch', '+330 minutes') AS started_ist FROM players WHERE finished_at IS NULL AND ended_at IS NULL ORDER BY started_at;"

# One guest
q "SELECT name, phone, claim_code, found_count, word_count, disqualified FROM players WHERE phone = '9876543210';"
```

Only read the database. To disqualify a player, use the admin page: the server keeps the game in
memory, so a change made in sqlite3 would be lost or overwritten.

**If the server restarts** (a crash, `docker compose restart`, or an instance reboot), nothing is lost.
Every play, find and time is written to SQLite before the server answers, and is read back on start.
Docker restarts the api by itself (`restart: unless-stopped`). Phones reconnect automatically: the
scoreboard retries within 1–30 s, and a guest mid-game reopens the page and resumes.

## 7. Updating the code

```bash
cd ~/leo && git pull && cd deploy/ec2 && docker compose up -d --build
docker compose ps
```

This rebuilds the image (only the changed parts) and restarts the api. Live WebSockets drop for about a
second and then reconnect by themselves. After editing only the `Caddyfile`, run
`docker compose restart caddy`.

## 8. Emergencies

- **Is it up?** Run `docker compose ps` and `curl -s https://api.<your-domain>/api/wedding/health`.
  If the api isn't healthy, read `docker compose logs --tail=200 api`.
- **Reboot:** `sudo reboot`. Docker starts at boot and brings all three containers back. Check
  `docker compose ps` after a minute. The Elastic IP stays the same.
- **Disk full?** Check `df -h /`, `docker system df` and `sudo du -sh backups`. These are safe to clear:
  the Docker build cache (`docker builder prune -f`), old journal logs
  (`sudo journalctl --vacuum-size=200M`) and the apt cache (`sudo apt-get clean`). **Never** clear
  Docker volumes.
- **Restore a backup** (for a damaged database). Stop the api first. The current files are moved
  aside, not deleted:

  ```bash
  sudo ls -lt backups | head                # pick a file
  B=wedding-20261212T153000Z.db             # <- the one you picked
  docker compose stop api backup            # caddy can stay up (it answers 502 meanwhile)
  docker compose run --rm --no-deps -T -v "$PWD/backups:/backups:ro" --entrypoint sh api -c "
    set -e; cd /data; old=replaced-\$(date -u +%Y%m%dT%H%M%SZ); mkdir \$old
    for f in wedding.db wedding.db-wal wedding.db-shm; do if [ -e \$f ]; then mv \$f \$old/; fi; done
    cp /backups/$B wedding.db
    sqlite3 wedding.db 'PRAGMA integrity_check; SELECT COUNT(*) AS players FROM players;'"
  docker compose up -d
  docker compose ps
  ```

  The check should print `ok` and the player count. The old files stay in the volume under
  `/data/replaced-<time>/`.

### Optional: a copy in S3

Backups are local (in `deploy/ec2/backups`, newest 300). To also keep a copy in S3:

1. Install the AWS CLI v2 with the official installer (not the snap):

   ```bash
   sudo apt-get install -y unzip
   curl -sSo /tmp/awscliv2.zip https://awscli.amazonaws.com/awscli-exe-linux-x86_64.zip
   unzip -q /tmp/awscliv2.zip -d /tmp
   sudo /tmp/aws/install
   ```

2. Give the instance an IAM role that may only add objects: `s3:PutObject` on
   `arn:aws:s3:::<bucket>/zhi-wedding/*` and nothing else, no delete. Run this by hand when you want a
   copy (e.g. after the game closes, after results):

   ```bash
   latest=$(sudo sh -c 'ls -1t backups/wedding-*.db | head -n 1') && sudo aws s3 cp --no-progress "$latest" "s3://<bucket>/zhi-wedding/$(basename "$latest" .db)-$(hostname)-$(openssl rand -hex 4).db"
   ```

**S3 rules for this bucket (the owner's, no exceptions):**

- Every upload goes to a **new, unique key** (the timestamp plus a random suffix). Never overwrite.
- Never delete anything: no `aws s3 rm`, no `aws s3 mv`, no `aws s3 sync --delete`, no delete APIs.
- No lifecycle rules and no expiration. Never suspend versioning.

## 9. Rollback (only before the game opens)

Removing `VITE_API_BASE` in Cloudflare (or the `.env.production` line) and redeploying sends the shop
back to the Cloudflare Worker API on its own origin. **That API has its own, separate data.** Plays on
EC2 would not be there. So only roll back **before Saturday 06:00 IST**. After the game opens, fix
forward on EC2 (restart, restore, reboot).

## 10. After the event

Keep the instance running until the results (Sunday 18:00 IST) have been seen and **the winners are
paid**. While it is stopped, the shop's wedding pages can't load the board. Then:

1. Copy the final database to your laptop:

   ```bash
   docker compose exec -T api sqlite3 /data/wedding.db ".backup '/tmp/wedding-final.db'"
   docker compose cp api:/tmp/wedding-final.db ~/wedding-final.db
   sudo tar czf ~/wedding-backups.tgz backups && sudo chown "$USER" ~/wedding-backups.tgz
   ```

   On the laptop:
   `scp -i your-key.pem ubuntu@<ELASTIC-IP>:wedding-final.db ubuntu@<ELASTIC-IP>:wedding-backups.tgz .`

2. Take a snapshot: EC2 → Volumes → select the instance's volume → Actions → **Create snapshot**.
3. **Stop** the instance (Instance state → Stop). Don't **terminate** it until the winners are paid
   and nobody disputes the results. A stopped instance costs no compute, but its disk, the snapshot and
   the Elastic IP still cost a little (below).

## Rough cost (approximate, INR)

On-demand Mumbai prices; check the AWS pricing calculator. AWS India bills add 18% GST.

| Item                                  | 3–4 days running        | Per month after stopping |
| ------------------------------------- | ----------------------- | ------------------------ |
| t3.small instance                     | ~₹150–200               | ₹0 (stopped)             |
| 20 GB gp3 disk                        | ~₹15–20                 | ~₹160                    |
| Elastic IP (public IPv4)              | ~₹30–40                 | ~₹320 (release when done)|
| Data out (a few GB, 100 GB/month free)| ~₹0                     | ₹0                       |
| Snapshot (only used blocks, ~2–3 GB)  | —                       | ~₹10–15                  |
| **Total**                             | **about ₹250–350 + GST**| **about ₹500/month**     |

To end the monthly cost, terminate the instance and release the Elastic IP. Do that only once the
winners are paid and the database copy is safely on your laptop. The snapshot can stay as a cheap
archive.
