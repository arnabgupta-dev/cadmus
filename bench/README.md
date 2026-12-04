# Cadmus benchmarks

How fast Cadmus answers, how that holds up under load, and what it costs over plain axum.

```sh
cargo run -p cadmus-bench --release -- run                # every scenario, a report
cargo run -p cadmus-bench --release -- run --capacity     # also the highest rate within a p99 target
cargo bench -p cadmus-bench                               # cost per request, in process
cargo run -p cadmus-bench --release --features postgres -- compare --database-url ...  # against Express, Fastify, FastAPI
```

Always `--release`: a debug build is several times slower, and the report says so.

## How it measures

**Open loop.** Requests leave at a fixed rate whatever the server does, and each one's
latency counts from when it was *due* to leave. A tool that waits for each answer before
sending the next slows down exactly when the server does, never sees the queue that builds,
and reports percentiles that look fine while users wait ("coordinated omission"). Here a
request held up by a slow server is charged the whole wait.

**On time, and checked.** Timers wake in whole milliseconds, which would send requests up
to a millisecond late and count that as latency: more than the whole cost of a simple
request. The generator sleeps until just before each request is due and spins for the rest,
and it measures how late it actually sent each one. The report gives that figure; when it is
not small next to the latencies, the generator was the bottleneck, not the server.

**Percentiles, not just requests per second.** Each scenario reports p50, p90, p99, p99.9
and the maximum, the rate actually answered, the share of errors, and the server's peak
memory (every process it runs, each at its proportional share). A peak rate says little
on its own; what matters is the rate a service can keep *while* its p99 stays acceptable,
which `--capacity` finds (see below).

**The server in its own process.** `run` starts the benchmark app (and a plain axum server
for comparison) as separate processes, so the memory reported is the server's alone. Both
use the production entry point, the `serve` command.

**Fixed settings, named in every report.** Rate limits and login limits are off (they would
answer `429`); the request log is off unless `--log` (writing a line per request costs more
than most requests); the database is a new SQLite file unless `--database-url`.

## The scenarios

| Scenario | Sends | Default rate /s |
|---|---|---:|
| `bare` | a route on plain axum, with nothing of Cadmus: the baseline | 2000 |
| `hello` | the same route through the layers Cadmus puts around every route (request id, request log, time limit, connection limits; rate limits off) | 2000 |
| `list` | a page of 25 items through the REST API, with a login token | 500 |
| `filter` | a filtered, sorted page of items | 500 |
| `search` | a text search over every item | 200 |
| `api-key` | one item with an API key, which costs a lookup per request | 500 |
| `admin` | the admin's list page, rendered | 200 |
| `create` | a new item through the REST API | 200 |
| `login` | a password login: Argon2, run a few at a time | 20 |
| `slow-clients` | the `hello` route while 1200 connections send headers that never end, more than the server's 1000 connections | 1000 |

`hello` against `bare` is the framework's own cost. `slow-clients` shows that clients that
hold connections without finishing a request do not keep others out: the report says how
many of them the server closed to make room.

Pick some with `--scenario list --scenario filter`; scale every rate with `--rate-scale 2`;
change the length with `--secs` and `--warmup`.

## Capacity

`run --capacity` finds, for `hello` and `list`, the highest rate at which p99 stays under
`--slo-ms` (50 by default) with under 0.1% errors and the whole rate answered: doubling from
250 a second until a rate fails, then narrowing the gap. That number, with its p99, is the
one to compare between versions or machines.

## Compared with other frameworks

`compare` sends the same scenarios to Cadmus and to the same app written on Express,
Fastify and FastAPI ([compare/](compare/README.md)), one server at a time, each on a new
database of the same PostgreSQL server, and writes one report:

```sh
cargo run -p cadmus-bench --release --features postgres -- compare \
    --database-url postgres://postgres:test@127.0.0.1:55432/postgres --capacity --out report.md
```

It needs podman (or `--container docker`) for the other servers, and PostgreSQL on the
host's network rather than behind a published port, whose proxy would be measured instead
(see [compare/](compare/README.md)). `--servers cadmus,fastapi`
picks some, `--connections` sets the database connections each server keeps in all (48 by
default), and `--capacity-for` the scenarios the capacity search runs.

Published runs are kept in [results/](results/), each as its report and its `--json`
output, and summarised on the documentation's Benchmarks page (`cli/docs/benchmarks.md`).

## Loading a server of your own

`load` sends one kind of request to any running server:

```sh
LOG_LEVEL=warn cargo run -p cadmus-bench --release -- serve --bind 127.0.0.1:3000 &
cargo run -p cadmus-bench --release -- load --url http://127.0.0.1:3000 \
    --path '/api/item?per_page=25' --header 'Authorization: Bearer ...' --rate 1000 --secs 30
```

- **Overload:** a `--rate` above the capacity. A healthy server answers some requests late
  or with `503` and recovers when the load stops; memory stays bounded.
- **Soak:** `--secs 3600` at about 70% of capacity. Memory should level off, not climb.
- **Slow clients:** `--slow-clients 1200` holds that many connections open, sending
  headers that never end, while measuring.
- **Memory:** `--pid <server pid>` reports its resident memory (Linux).

## Reading the results honestly

- **Same machine, same CPUs.** `run` loads from the machine the server runs on, so the two
  compete for CPU, and the network is the loopback. For numbers to publish, run `serve` on
  one machine and `load` on another, pinned versions, three runs, the median.
- **Compare like with like.** The same machine, build and database between runs; the JSON
  output (`--json`) is for comparing them.
- **SQLite writes one at a time.** The `create` scenario's numbers are SQLite's; run it on
  PostgreSQL (`--features postgres`, `--database-url`) for a server database.
- **`login` is meant to be slow.** Argon2 takes tens of milliseconds and a lot of memory on
  purpose, and Cadmus runs as many at once as there are processors; more wait their turn.

## In-process cost

`cargo bench -p cadmus-bench` (Criterion) times single requests through the router, with no
network: plain axum, the same route through Cadmus, a REST page, an admin page. It is for
catching regressions between commits, not for latency under load.
