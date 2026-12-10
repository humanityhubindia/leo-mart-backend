# leo-mart-backend

Game API for the Zhi-Mart wedding word hunt (Vikash & Hasika, Sat 12 Dec 2026): a Rust server
(axum + SQLite) that runs on one EC2 instance in Mumbai with Docker Compose. The shop frontend stays
in `leo-mart` on Cloudflare and calls this API through `VITE_API_BASE`.

- `backend/server/`: the server (`zhi-wedding-server`).
- `backend/game/`: the game logic crate (puzzles, checks, claim codes).
- `backend/data/zhi-words.json`: the 100 Tamil words with ழி.
- `backend/API.md`: the API contract.
- `deploy/ec2/`: Dockerfile, docker-compose.yml, Caddyfile, `.env.example` and the runbook.

Start everything (on the server):

```bash
git clone https://github.com/humanityhubindia/leo-mart-backend.git ~/leo
cd ~/leo/deploy/ec2
cp .env.example .env && chmod 600 .env && nano .env   # ADMIN_KEY, API_DOMAIN, ALLOWED_ORIGINS
docker compose up -d --build
docker compose ps
```

Full steps: [deploy/ec2/README.md](deploy/ec2/README.md).
