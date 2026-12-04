# The same app on other frameworks

The Cadmus benchmark app written again on **Express**, **Fastify** (Node.js) and **FastAPI**
(Python), so that `cadmus-bench compare` can send all of them the same requests:

```sh
podman run -d --name cadmus-pg --network host -e POSTGRES_PASSWORD=test \
    postgres:17 -c port=55432 -c listen_addresses=127.0.0.1
cargo run -p cadmus-bench --release --features postgres -- compare \
    --database-url postgres://postgres:test@127.0.0.1:55432/postgres --capacity --out report.md
```

It builds the images here (podman, or `--container docker`), then runs each server alone,
one after the other, each on a new database of that PostgreSQL server, and writes one report.

**Run PostgreSQL on the host's network**, as above, not behind a published port
(`-p 55432:5432`). Rootless podman forwards a published port through a user-space proxy
(`pasta` or `slirp4netns`) that handles every packet on one core: it tops out around 30,000
to 60,000 database round trips a second, every server then measures the proxy, and the one
making the most round trips looks slowest. On a quiet machine, also check that nothing else
is busy (`top`) before a run.

## What each server does

Every server answers the same addresses with the same JSON, and does the same work for
each request:

| Request | Work |
|---|---|
| `GET /bench/hello` | answers `hello` |
| `GET /api/item?...` (login token) | checks the token (HS256), loads the account, checks it may view items, counts the matching rows, fetches a page of 25 |
| `GET /api/item/1` (API key) | looks the key up by its SHA-256 digest, loads the account, fetches the row |
| `GET /admin/item` (cookie) | checks the session cookie, loads the account, counts and fetches 25 rows, renders an HTML page from a template |
| `POST /api/item` | checks the token, loads the account, validates the fields, inserts the row and answers it |
| `POST /api/auth/token` | checks the password with Argon2id at Cadmus's cost (19 MiB, 2 passes, 1 lane) |

The rows are the same (10,000 items, the same values), the tables have the same indexes
(none beyond the keys), and the runner runs `ANALYZE` on each database once its server has
started.

## How each runs

Each runs the way it is usually run in production:

- **Cadmus**: one process using every CPU, with a pool of `--connections` (48) database
  connections.
- **Express 5 / Fastify 5**: Node.js's cluster module, one process per CPU, `pg` with
  `--connections` divided between them (2 each on 24 CPUs), `NODE_ENV=production`, EJS
  templates (cached). Fastify declares response schemas, as its documentation recommends
  for speed.
- **FastAPI**: uvicorn with uvloop and httptools, one worker per CPU, SQLAlchemy 2 (async,
  asyncpg) with Pydantic models, Jinja2 templates; Argon2 runs off the event loop, as
  FastAPI recommends for CPU work.

Time limits are Cadmus's where the server has the same setting: 30 seconds for a request's
headers and for the whole request, 620 seconds for idle kept-alive connections. Node.js
has all three; uvicorn has only the last. None of the others limits how many connections
are open at once by default, and none is given a limit here; Cadmus's default is 10,000.

The versions are pinned (`package-lock.json`, `requirements.txt`) and printed in the
report, with how many processes and connections each ran.

## What differs, and is not hidden

- **Cadmus does more per request**: every answer gets a request id, security headers
  (HSTS, `X-Content-Type-Options`, a content security policy on pages) and a time limit;
  the account's password fingerprint is checked in the token. The others do only what the
  table above says.
- **The admin page** of Cadmus is its real admin (about 54 KB: navigation, filters, bulk
  actions, scripts); the others render a simpler page of about 8 KB. The report gives each
  answer's size.
- **Processes**: Node.js and Python run one process per CPU, each with its own memory;
  the report counts every process of a server, each at its proportional share (PSS), so
  memory the workers share is counted once.
- **Containers**: the other servers run in containers on the host's network; Cadmus runs
  directly. Neither costs measurable time here, but it is a difference.
