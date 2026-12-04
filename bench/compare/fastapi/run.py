"""Starts the FastAPI benchmark app: tables and rows once, then uvicorn with one worker per
CPU, as FastAPI apps run in production. Prints `listening on <address>` once it answers,
which is what the benchmark runner waits for."""

import asyncio
import os
import sys
import time
import urllib.request

import asyncpg

PORT = int(os.environ.get("PORT", "3000"))
WORKERS = int(os.environ.get("WORKERS", str(os.cpu_count() or 1)))
ROWS = int(os.environ.get("ROWS", "10000"))


async def setup() -> None:
    from app import HASHER, PASSWORD, USERNAME, Base, engine

    async with engine.begin() as connection:
        await connection.run_sync(Base.metadata.create_all)
    await engine.dispose()
    db = await asyncpg.connect(os.environ["DATABASE_URL"])
    await db.execute(
        "INSERT INTO auth_user (username, password_hash, is_active, is_staff, is_superuser)"
        " VALUES ($1, $2, true, true, true)",
        USERNAME,
        HASHER.hash(PASSWORD),
    )
    # The same rows as the Cadmus benchmark app: 20 categories, prices from 0 to 999.
    await db.execute(
        "INSERT INTO item (name, category, price, in_stock)"
        " SELECT 'item ' || i, i % 20, (i * 37) % 1000, i % 3 <> 0"
        " FROM generate_series(1, $1) AS i",
        ROWS,
    )
    await db.close()


def versions() -> str:
    from importlib.metadata import version

    return (
        f"about: FastAPI {version('fastapi')} on Python {sys.version.split()[0]},"
        f" uvicorn {version('uvicorn')} with {WORKERS} workers,"
        f" SQLAlchemy {version('sqlalchemy')} with asyncpg {version('asyncpg')},"
        f" {os.environ.get('POOL_PER_WORKER', '2')} database connections each"
    )


def wait_and_announce() -> None:
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/bench/hello", timeout=1):
                break
        except OSError:
            time.sleep(0.2)
    # The first worker answers; give the others time to finish starting.
    time.sleep(3)
    print(versions(), flush=True)
    print(f"listening on http://127.0.0.1:{PORT}", flush=True)


def main() -> None:
    asyncio.run(setup())
    # A short-lived child announces the server; this process becomes uvicorn, so that the
    # memory measured is uvicorn's and its workers' alone.
    if os.fork() == 0:
        wait_and_announce()
        os._exit(0)
    os.execv(
        sys.executable,
        [
            sys.executable, "-m", "uvicorn", "app:app",
            "--host", "127.0.0.1",
            "--port", str(PORT),
            "--workers", str(WORKERS),
            "--no-access-log",
            "--log-level", "warning",
            # Cadmus's default; uvicorn has no setting for header or request time limits.
            "--timeout-keep-alive", "620",
        ],
    )


if __name__ == "__main__":
    main()
