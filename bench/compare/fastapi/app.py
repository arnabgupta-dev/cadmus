"""The benchmark app on FastAPI: SQLAlchemy 2 (async, asyncpg), Pydantic models, Jinja2.

Each request does what the Cadmus benchmark app does for it: check the login, load the
account, then count and fetch a page.
"""

import hashlib
import os
import secrets
from datetime import datetime, timedelta, timezone
from typing import Annotated, Optional

import jwt
from argon2 import PasswordHasher, Type
from argon2.exceptions import VerificationError
from fastapi import Depends, FastAPI, Form, HTTPException, Query, Request
from fastapi.responses import HTMLResponse, PlainTextResponse, RedirectResponse
from fastapi.templating import Jinja2Templates
from pydantic import BaseModel, ConfigDict, Field, StrictBool, StrictInt
from sqlalchemy import Boolean, DateTime, ForeignKey, Integer, String, func, select
from sqlalchemy.ext.asyncio import AsyncSession, async_sessionmaker, create_async_engine
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column
from starlette.concurrency import run_in_threadpool

USERNAME = "bench"
PASSWORD = "a benchmark password, long enough"
SECRET = "benchmark-secret-benchmark-secret-0123456789"
TOKEN_SECS = 3600
# The same Argon2id cost as Cadmus: 19 MiB, two passes, one lane.
HASHER = PasswordHasher(time_cost=2, memory_cost=19456, parallelism=1, type=Type.ID)


def database_url() -> str:
    url = os.environ["DATABASE_URL"]
    return url.replace("postgres://", "postgresql+asyncpg://", 1)


class Base(DeclarativeBase):
    pass


class User(Base):
    __tablename__ = "auth_user"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    username: Mapped[str] = mapped_column(String(150), unique=True)
    password_hash: Mapped[str] = mapped_column(String)
    is_active: Mapped[bool] = mapped_column(Boolean)
    is_staff: Mapped[bool] = mapped_column(Boolean)
    is_superuser: Mapped[bool] = mapped_column(Boolean)


class UserPermission(Base):
    __tablename__ = "auth_user_permission"
    user_id: Mapped[int] = mapped_column(ForeignKey("auth_user.id"), primary_key=True)
    codename: Mapped[str] = mapped_column(String(100), primary_key=True)


class ApiKey(Base):
    __tablename__ = "auth_api_key"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    user_id: Mapped[int] = mapped_column(ForeignKey("auth_user.id"))
    name: Mapped[str] = mapped_column(String(100))
    digest: Mapped[str] = mapped_column(String(64), unique=True)
    expires: Mapped[Optional[datetime]] = mapped_column(DateTime(timezone=True))


class Item(Base):
    __tablename__ = "item"
    id: Mapped[int] = mapped_column(Integer, primary_key=True)
    name: Mapped[str] = mapped_column(String(255))
    category: Mapped[int] = mapped_column(Integer)
    price: Mapped[int] = mapped_column(Integer)
    in_stock: Mapped[bool] = mapped_column(Boolean)


engine = create_async_engine(
    database_url(),
    pool_size=int(os.environ.get("POOL_PER_WORKER", "2")),
    max_overflow=0,
)
Session = async_sessionmaker(engine, expire_on_commit=False)


async def session():
    async with Session() as s:
        yield s


Db = Annotated[AsyncSession, Depends(session)]


class ItemOut(BaseModel):
    model_config = ConfigDict(from_attributes=True)
    id: int
    name: str
    category: int
    price: int
    in_stock: bool


class ItemIn(BaseModel):
    name: str = Field(min_length=1, max_length=255)
    category: StrictInt
    price: StrictInt
    in_stock: StrictBool


class Meta(BaseModel):
    total: int
    page: int
    per_page: int


class ItemPage(BaseModel):
    data: list[ItemOut]
    meta: Meta


class Credentials(BaseModel):
    username: str
    password: str


class NewKey(BaseModel):
    name: str = Field(default="key", max_length=100)
    expires_in_days: Optional[int] = None


app = FastAPI(docs_url=None, redoc_url=None, openapi_url=None)
templates = Jinja2Templates(directory=os.path.join(os.path.dirname(__file__), "templates"))


async def active_user(db: AsyncSession, user_id: int) -> Optional[User]:
    user = await db.get(User, user_id)
    return user if user is not None and user.is_active else None


async def can(db: AsyncSession, user: User, codename: str) -> bool:
    """Whether `user` may do `codename` (`item:view`): superusers may do anything."""
    if user.is_superuser:
        return True
    found = await db.scalar(
        select(UserPermission.user_id).where(
            UserPermission.user_id == user.id, UserPermission.codename == codename
        )
    )
    return found is not None


async def from_token(db: AsyncSession, token: str) -> Optional[User]:
    try:
        claims = jwt.decode(token, SECRET, algorithms=["HS256"])
    except jwt.InvalidTokenError:
        return None
    return await active_user(db, int(claims["sub"]))


def digest(key: str) -> str:
    return hashlib.sha256(key.encode()).hexdigest()


async def from_api_key(db: AsyncSession, key: str) -> Optional[User]:
    user_id = await db.scalar(
        select(ApiKey.user_id).where(
            ApiKey.digest == digest(key),
            (ApiKey.expires.is_(None)) | (ApiKey.expires > func.now()),
        )
    )
    return await active_user(db, user_id) if user_id is not None else None


async def api_user(request: Request, db: Db) -> User:
    """The account a REST API request comes from: a login token or an API key."""
    auth = request.headers.get("authorization", "")
    user = None
    if auth.startswith("Bearer "):
        token = auth[7:]
        user = await (from_api_key(db, token) if token.startswith("fk_") else from_token(db, token))
    elif key := request.headers.get("x-api-key"):
        user = await from_api_key(db, key)
    if user is None:
        raise HTTPException(401, "log in first")
    return user


ApiUser = Annotated[User, Depends(api_user)]


async def check_login(db: AsyncSession, username: str, password: str) -> Optional[User]:
    user = await db.scalar(select(User).where(User.username == username))
    if user is None or not user.is_active:
        return None
    try:
        # Argon2 takes milliseconds of CPU: off the event loop, as FastAPI recommends.
        await run_in_threadpool(HASHER.verify, user.password_hash, password)
    except VerificationError:
        return None
    return user


def token(user: User) -> str:
    expires = datetime.now(timezone.utc) + timedelta(seconds=TOKEN_SECS)
    return jwt.encode({"sub": str(user.id), "exp": expires}, SECRET, algorithm="HS256")


@app.get("/bench/hello", response_class=PlainTextResponse)
async def hello():
    return "hello"


@app.post("/api/auth/token")
async def login(credentials: Credentials, db: Db):
    user = await check_login(db, credentials.username, credentials.password)
    if user is None:
        raise HTTPException(401, "wrong username or password")
    return {"token": token(user), "expires_in": TOKEN_SECS}


@app.post("/api/auth/me/api-keys", status_code=201)
async def new_api_key(body: NewKey, user: ApiUser, db: Db):
    key = "fk_" + secrets.token_urlsafe(32)
    expires = (
        datetime.now(timezone.utc) + timedelta(days=body.expires_in_days)
        if body.expires_in_days is not None
        else None
    )
    db.add(ApiKey(user_id=user.id, name=body.name, digest=digest(key), expires=expires))
    await db.commit()
    return {"key": key, "name": body.name}


SORTABLE = {"id", "name", "category", "price", "in_stock"}


async def item_page(
    db: AsyncSession,
    per_page: int,
    page: int,
    category: Optional[int],
    price__gte: Optional[int],
    sort: Optional[str],
    q: Optional[str],
) -> ItemPage:
    query = select(Item)
    if category is not None:
        query = query.where(Item.category == category)
    if price__gte is not None:
        query = query.where(Item.price >= price__gte)
    if q:
        query = query.where(Item.name.icontains(q, autoescape=True))
    order = [Item.id.asc()]
    if sort:
        field = sort.removeprefix("-")
        if field not in SORTABLE:
            raise HTTPException(400, "bad sort")
        column = getattr(Item, field)
        first = column.desc() if sort.startswith("-") else column.asc()
        order = [first] if field == "id" else [first, Item.id.asc()]
    total = await db.scalar(select(func.count()).select_from(query.subquery()))
    rows = await db.scalars(query.order_by(*order).limit(per_page).offset((page - 1) * per_page))
    return ItemPage(
        data=[ItemOut.model_validate(row) for row in rows],
        meta=Meta(total=total, page=page, per_page=per_page),
    )


@app.get("/api/item", response_model=ItemPage)
async def list_items(
    user: ApiUser,
    db: Db,
    per_page: Annotated[int, Query(ge=1, le=100)] = 25,
    page: Annotated[int, Query(ge=1)] = 1,
    category: Optional[int] = None,
    price__gte: Optional[int] = None,
    sort: Optional[str] = None,
    q: Optional[str] = None,
):
    if not await can(db, user, "item:view"):
        raise HTTPException(403, "not allowed")
    return await item_page(db, per_page, page, category, price__gte, sort, q)


@app.get("/api/item/{item_id}", response_model=ItemOut)
async def get_item(item_id: int, user: ApiUser, db: Db):
    if not await can(db, user, "item:view"):
        raise HTTPException(403, "not allowed")
    item = await db.get(Item, item_id)
    if item is None:
        raise HTTPException(404, "no such item")
    return item


@app.post("/api/item", response_model=ItemOut, status_code=201)
async def create_item(body: ItemIn, user: ApiUser, db: Db):
    if not await can(db, user, "item:add"):
        raise HTTPException(403, "not allowed")
    item = Item(**body.model_dump())
    db.add(item)
    await db.commit()
    return item


@app.post("/admin/login")
async def admin_login(
    username: Annotated[str, Form()], password: Annotated[str, Form()], db: Db
):
    user = await check_login(db, username, password)
    if user is None or not user.is_staff:
        raise HTTPException(401, "wrong username or password")
    response = RedirectResponse("/admin/", status_code=303)
    response.set_cookie(
        "admin_token", token(user), httponly=True, samesite="strict", path="/admin"
    )
    return response


@app.get("/admin/item", response_class=HTMLResponse)
async def admin_items(
    request: Request,
    db: Db,
    page: Annotated[int, Query(ge=1)] = 1,
    q: Optional[str] = None,
):
    cookie = request.cookies.get("admin_token")
    user = await from_token(db, cookie) if cookie else None
    if user is None or not user.is_staff:
        return RedirectResponse("/admin/login", status_code=303)
    if not await can(db, user, "item:view"):
        raise HTTPException(403, "not allowed")
    found = await item_page(db, 25, page, None, None, None, q)
    return templates.TemplateResponse(
        request,
        "admin.html",
        {
            "user": user,
            "items": found.data,
            "total": found.meta.total,
            "page": found.meta.page,
            "pages": max(1, -(-found.meta.total // found.meta.per_page)),
            "q": q or "",
        },
    )
