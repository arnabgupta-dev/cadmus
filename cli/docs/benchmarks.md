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
commit `ce3d56c`). They show how the servers compare with each other, not what your app will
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
| A route answering `hello` | 192,000 | 176,000 | 224,000 | 112,000 |
| A page of 25 items (login token) | 14,000 | 14,000 | 14,000 | 2,750 |
| One item (API key) | 30,000 | 32,000 | 36,000 | 4,000 |
| The admin's list page (HTML) | 11,000 | 13,000 | 13,000 | 2,750 |
| Adding an item | 24,000 | 28,000 | 30,000 | 8,000 |

At those rates, 99% of Cadmus's answers took 3 to 9 ms. For the requests that use the
database, the Node.js servers' took 18 to 37 ms, and FastAPI's 25 to 50 ms.

## Latency at a steady rate

99th percentile, in milliseconds, at rates every server handles easily: what a client
waits on a normal day. Lower is better.

| Request | Rate | Cadmus | Express | Fastify | FastAPI |
|---|---:|---:|---:|---:|---:|
| `hello` | 2,000/s | 0.10 | 0.13 | 0.13 | 0.20 |
| A page of 25 items | 500/s | 0.90 | 1.01 | 1.09 | 2.57 |
| A filtered, sorted page | 500/s | 1.70 | 1.60 | 1.70 | 3.39 |
| A text search over every item | 200/s | 5.87 | 8.70 | 9.14 | 11.91 |
| One item (API key) | 500/s | 0.43 | 0.59 | 0.55 | 1.68 |
| The admin's list page | 200/s | 1.20 | 1.26 | 1.25 | 2.52 |
| Adding an item | 200/s | 1.00 | 0.91 | 1.12 | 1.93 |
| Logging in (Argon2id) | 20/s | 14.0 | 16.1 | 16.0 | 16.8 |
| `hello`, while 1,200 connections send headers that never end | 1,000/s | 0.10 | 0.13 | 0.10 | 0.20 |

## Memory

Peak memory while serving, every process of the server counted, each at its proportional
share (so memory the workers share is counted once):

| | Cadmus | Express | Fastify | FastAPI |
|---|---:|---:|---:|---:|
| Peak memory | 36 MiB | 500–630 MiB | 650–830 MiB | 1,450 MiB |

Holding 1,200 slow connections took Cadmus to 64 MiB.

## Reading the numbers

- **Cadmus does more per request.** Every answer carries a request id, security headers and
  a time limit, and login tokens are checked against the account's current password. The
  other apps do only what the comparison needs.
- **The admin page differs.** Cadmus's is its real admin, about 54 KB with navigation,
  filters and bulk actions; the others render a simple 8 KB page.
- **Past capacity**, every server slows down, and none of them failed requests (Cadmus at
  most 0.01%). While overloaded, Cadmus keeps answering 80 to 95% of its capacity; the
  Node.js servers keep all of theirs.
- **Slow clients**: at its connection limit (1000 by default), Cadmus closes connections
  that send nothing, so 1,200 of them cannot shut out other clients; the others have no
  limit and keep them all open.
- **FastAPI varies most** from run to run (its capacity for adding an item ranged from 3,750
  to 8,000 a second across runs); the others stayed within about 10%.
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
