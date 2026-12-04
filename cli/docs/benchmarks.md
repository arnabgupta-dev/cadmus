---
title: Benchmarks
section: Reference
order: 225
summary: How Cadmus compares with Express, Fastify and FastAPI serving the same app, and how to run the comparison yourself.
---

The same small app (items, accounts, a login, an API key and an admin page) written on
Cadmus, **Express** and **Fastify** (Node.js) and **FastAPI** (Python), all on the same
PostgreSQL server, sent the same requests by the same load generator. Every server answers
the same JSON and does the same work for each request: checks the login, loads the account,
checks its permission, then counts and fetches rows.

These numbers come from one machine and one run (4 December 2026, Cadmus 0.4 in development,
commit `6d498a5`). They show how the servers compare with each other, not what your app will
do in production: run it on your own hardware (see [Run it yourself](#run-it-yourself)).
The full report, with every setting and the raw results, is in the repository's
`bench/results/` folder.

## Setup

| | |
|---|---|
| Machine | AMD Ryzen 9 5900X (12 cores, 24 threads), Linux |
| Database | PostgreSQL 17 on the same machine, a new database for each server, 10,000 items |
| Database connections | 48 per server in all |
| Cadmus | one process using every CPU |
| Express 5.3, Fastify 5.12 | Node.js 24, 24 processes (cluster), `pg`, 2 database connections each |
| FastAPI 0.165 | Python 3.13, uvicorn with 24 workers, SQLAlchemy 2 with asyncpg, 2 connections each |
| Load | open loop: requests are sent on schedule whether or not earlier ones were answered, and latency counts from when each was due |

The other servers run the way their documentation recommends for production: one process
per CPU, production mode, response schemas on Fastify. Passwords use the same Argon2id cost
everywhere.

## Capacity

The most requests a second each server answered with 99% of them within 50 ms, fewer than
0.1% errors, and the whole rate answered. Higher is better.

| Request | Cadmus | Express | Fastify | FastAPI |
|---|---:|---:|---:|---:|
| A route answering `hello` | 144,000 | 192,000 | 224,000 | 112,000 |
| A page of 25 items (login token) | 15,000 | 14,000 | 14,000 | 3,000 |
| One item (API key) | 30,000 | 32,000 | 36,000 | 5,500 |
| The admin's list page (HTML) | 12,000 | 13,000 | 13,000 | 2,750 |
| Adding an item | 32,000 | 28,000 | 30,000 | 5,000 |

At those rates, 99% of Cadmus's answers took 2 to 26 ms. For the requests that use the
database, the Node.js servers' took 20 to 44 ms, and FastAPI's 25 to 50 ms.

Cadmus's `hello` capacity varies the most between runs (144,000 to 208,000 a second
today): the load generator opens connections in bursts, and past Cadmus's limit of 1000
the newest wait until older ones have been idle for half a second. The others have no
limit.

## Latency at a steady rate

99th percentile, in milliseconds, at rates every server handles easily: what a client
waits on a normal day. Lower is better.

| Request | Rate | Cadmus | Express | Fastify | FastAPI |
|---|---:|---:|---:|---:|---:|
| `hello` | 2,000/s | 0.09 | 0.15 | 0.12 | 0.20 |
| A page of 25 items | 500/s | 0.83 | 1.09 | 1.07 | 2.58 |
| A filtered, sorted page | 500/s | 1.46 | 1.70 | 1.70 | 3.54 |
| A text search over every item | 200/s | 4.92 | 9.22 | 9.29 | 11.86 |
| One item (API key) | 500/s | 0.39 | 0.59 | 0.55 | 1.95 |
| The admin's list page | 200/s | 1.20 | 1.25 | 1.18 | 2.37 |
| Adding an item | 200/s | 0.85 | 0.92 | 0.88 | 1.80 |
| Logging in (Argon2id) | 20/s | 14.3 | 16.6 | 17.0 | 15.7 |
| `hello`, while 1,200 connections send headers that never end | 1,000/s | 0.11 | 0.12 | 0.10 | 0.18 |

## Memory

Peak memory while serving, every process of the server counted, each at its proportional
share (so memory the workers share is counted once):

| | Cadmus | Express | Fastify | FastAPI |
|---|---:|---:|---:|---:|
| Peak memory | 38 MiB | 510–650 MiB | 630–840 MiB | 1,450 MiB |

Holding 1,200 slow connections took Cadmus to 66 MiB.

## Reading the numbers

- **Cadmus does more per request.** Every answer carries a request id, security headers and
  a time limit, and login tokens are checked against the account's current password. The
  other apps do only what the comparison needs.
- **The admin page differs.** Cadmus's is its real admin, about 54 KB with navigation,
  filters and bulk actions; the others render a simple 8 KB page.
- **Past capacity**, every server slows down, and none of them fails requests (Cadmus at
  most 0.02%). Held at 16,000 page requests a second for ten seconds, past its capacity,
  Cadmus kept answering 14,000 a second with no errors. The capacity search's own attempts
  past the limit show less, as each starts while the last one's backlog is still being
  answered.
- **Slow clients**: at its connection limit (1000 by default), Cadmus closes connections
  that send nothing, so 1,200 of them cannot shut out other clients; the others have no
  limit and keep them all open.
- **Runs vary.** FastAPI's capacity for adding an item ranged from 3,750 to 8,000 a second
  across runs, and Cadmus's `hello` as above; the rest stayed within about 10%.
- **One machine**: the load generator, the server and PostgreSQL share 24 CPU threads, so
  a server that uses less CPU leaves more for the database.

## Run it yourself

The comparison needs PostgreSQL and podman (or docker) for the other servers. Run
PostgreSQL on the host's network: a published container port goes through a proxy that
handles every packet on one core and would be measured instead of the servers.

```sh
podman run -d --name cadmus-pg --network host -e POSTGRES_PASSWORD=test \
    postgres:17 -c port=55432 -c listen_addresses=127.0.0.1
cargo run -p cadmus-bench --release --features postgres -- compare \
    --database-url postgres://postgres:test@127.0.0.1:55432/postgres --capacity --out report.md
```

It builds the other servers' images, runs each server alone on a new database, and writes
a report like the one above, with `--json` for the raw results. Close other busy programs
first. To measure Cadmus alone, on SQLite or PostgreSQL:

```sh
cargo run -p cadmus-bench --release -- run --capacity
```

The repository's `bench/README.md` lists every scenario and option, and `bench/compare/`
holds the other servers' code.
