'use strict';
// What the Express and Fastify servers share: settings, the database, logins and the
// item queries. Each request does what the Cadmus benchmark app does for it: check the
// login, load the account, then count and fetch a page.

const crypto = require('node:crypto');
const os = require('node:os');
const pg = require('pg');
const argon2 = require('argon2');
const jwt = require('jsonwebtoken');

const USERNAME = 'bench';
const PASSWORD = 'a benchmark password, long enough';
const SECRET = 'benchmark-secret-benchmark-secret-0123456789';
// The same Argon2id cost as Cadmus: 19 MiB, two passes, one lane.
const ARGON2 = { type: argon2.argon2id, memoryCost: 19456, timeCost: 2, parallelism: 1 };
const TOKEN_SECS = 3600;

const config = {
  port: Number(process.env.PORT || 3000),
  databaseUrl: process.env.DATABASE_URL,
  rows: Number(process.env.ROWS || 10000),
  workers: Number(process.env.WORKERS || os.availableParallelism()),
  poolPerWorker: Number(process.env.POOL_PER_WORKER || 2),
  // Cadmus's defaults, where Node has the same setting.
  headersTimeoutMs: 30_000,
  requestTimeoutMs: 30_000,
  keepAliveTimeoutMs: 620_000,
};

/** Tables, the account and the items, once, before the workers start. */
async function setup() {
  const client = new pg.Client({ connectionString: config.databaseUrl });
  await client.connect();
  await client.query(`
    CREATE TABLE auth_user (
      id serial PRIMARY KEY,
      username varchar(150) NOT NULL UNIQUE,
      password_hash text NOT NULL,
      is_active boolean NOT NULL,
      is_staff boolean NOT NULL,
      is_superuser boolean NOT NULL
    );
    CREATE TABLE auth_user_permission (
      user_id integer NOT NULL REFERENCES auth_user (id),
      codename varchar(100) NOT NULL,
      PRIMARY KEY (user_id, codename)
    );
    CREATE TABLE auth_api_key (
      id serial PRIMARY KEY,
      user_id integer NOT NULL REFERENCES auth_user (id),
      name varchar(100) NOT NULL,
      digest char(64) NOT NULL UNIQUE,
      expires timestamptz
    );
    CREATE TABLE item (
      id serial PRIMARY KEY,
      name varchar(255) NOT NULL,
      category integer NOT NULL,
      price integer NOT NULL,
      in_stock boolean NOT NULL
    );
  `);
  const hash = await argon2.hash(PASSWORD, ARGON2);
  await client.query(
    'INSERT INTO auth_user (username, password_hash, is_active, is_staff, is_superuser) VALUES ($1, $2, true, true, true)',
    [USERNAME, hash],
  );
  // The same rows as the Cadmus benchmark app: 20 categories, prices from 0 to 999.
  await client.query(
    `INSERT INTO item (name, category, price, in_stock)
     SELECT 'item ' || i, i % 20, (i * 37) % 1000, i % 3 <> 0 FROM generate_series(1, $1) AS i`,
    [config.rows],
  );
  await client.end();
}

function pool() {
  return new pg.Pool({ connectionString: config.databaseUrl, max: config.poolPerWorker });
}

const USER_COLUMNS = 'id, username, is_active, is_staff, is_superuser';

async function activeUser(db, sql, value) {
  const { rows } = await db.query(`SELECT ${USER_COLUMNS} FROM auth_user WHERE ${sql}`, [value]);
  const user = rows[0];
  return user && user.is_active ? user : null;
}

/** Whether `user` may do `codename` (`item:view`): superusers may do anything. */
async function can(db, user, codename) {
  if (user.is_superuser) return true;
  const { rows } = await db.query(
    'SELECT 1 FROM auth_user_permission WHERE user_id = $1 AND codename = $2',
    [user.id, codename],
  );
  return rows.length > 0;
}

function fromToken(db, token) {
  let claims;
  try {
    claims = jwt.verify(token, SECRET, { algorithms: ['HS256'] });
  } catch {
    return null;
  }
  return activeUser(db, 'id = $1', Number(claims.sub));
}

function digest(key) {
  return crypto.createHash('sha256').update(key).digest('hex');
}

async function fromApiKey(db, key) {
  const { rows } = await db.query(
    'SELECT user_id FROM auth_api_key WHERE digest = $1 AND (expires IS NULL OR expires > now())',
    [digest(key)],
  );
  return rows[0] ? activeUser(db, 'id = $1', rows[0].user_id) : null;
}

/** The account a REST API request comes from: a login token or an API key. */
function apiUser(db, headers) {
  const auth = headers.authorization;
  if (auth && auth.startsWith('Bearer ')) {
    const token = auth.slice(7);
    return token.startsWith('nk_') ? fromApiKey(db, token) : fromToken(db, token);
  }
  const key = headers['x-api-key'];
  return key ? fromApiKey(db, key) : null;
}

function cookie(header, name) {
  for (const part of (header || '').split(';')) {
    const [key, ...rest] = part.trim().split('=');
    if (key === name) return rest.join('=');
  }
  return null;
}

/** The account an admin page request comes from: its session cookie. */
async function adminUser(db, headers) {
  const token = cookie(headers.cookie, 'admin_token');
  const user = token ? await fromToken(db, token) : null;
  return user && user.is_staff ? user : null;
}

/** Checks a username and password; the account if they match. */
async function login(db, username, password) {
  if (typeof username !== 'string' || typeof password !== 'string') return null;
  const { rows } = await db.query(
    `SELECT ${USER_COLUMNS}, password_hash FROM auth_user WHERE username = $1`,
    [username],
  );
  const user = rows[0];
  if (!user || !user.is_active) return null;
  return (await argon2.verify(user.password_hash, password)) ? user : null;
}

function token(user) {
  return jwt.sign({ sub: String(user.id) }, SECRET, { algorithm: 'HS256', expiresIn: TOKEN_SECS });
}

async function newApiKey(db, user, body) {
  const name = body && typeof body.name === 'string' ? body.name.slice(0, 100) : 'key';
  const days = body && Number.isInteger(body.expires_in_days) ? body.expires_in_days : null;
  const key = `nk_${crypto.randomBytes(32).toString('base64url')}`;
  await db.query(
    `INSERT INTO auth_api_key (user_id, name, digest, expires)
     VALUES ($1, $2, $3, CASE WHEN $4::int IS NULL THEN NULL ELSE now() + make_interval(days => $4::int) END)`,
    [user.id, name, digest(key), days],
  );
  return { key, name };
}

const ITEM_COLUMNS = 'id, name, category, price, in_stock';
const SORTABLE = new Set(['id', 'name', 'category', 'price', 'in_stock']);

function whole(text, fallback) {
  if (text === undefined) return fallback;
  return /^-?\d+$/.test(text) ? Number(text) : NaN;
}

/**
 * A page of items for these query parameters, as Cadmus answers it:
 * `{data, meta: {total, page, per_page}}`, or `{error}` for a bad parameter.
 */
async function listItems(db, query, perPageDefault = 25) {
  const perPage = whole(query.per_page, perPageDefault);
  const page = whole(query.page, 1);
  if (!(perPage >= 1 && perPage <= 100) || !(page >= 1)) return { error: 'bad page' };
  const where = [];
  const params = [];
  for (const [name, op] of [['category', '='], ['price', '='], ['category__gte', '>='], ['price__gte', '>=']]) {
    if (query[name] === undefined) continue;
    const value = whole(query[name]);
    if (Number.isNaN(value)) return { error: `bad ${name}` };
    params.push(value);
    where.push(`${name.split('__')[0]} ${op} $${params.length}`);
  }
  if (query.q) {
    params.push(`%${query.q.replace(/[\\%_]/g, (c) => `\\${c}`)}%`);
    where.push(`name ILIKE $${params.length}`);
  }
  let order = 'id ASC';
  if (query.sort) {
    const field = query.sort.replace(/^-/, '');
    if (!SORTABLE.has(field)) return { error: 'bad sort' };
    order = `${field} ${query.sort.startsWith('-') ? 'DESC' : 'ASC'}${field === 'id' ? '' : ', id ASC'}`;
  }
  const filter = where.length ? `WHERE ${where.join(' AND ')}` : '';
  const counted = await db.query(`SELECT COUNT(*) AS total FROM item ${filter}`, params);
  const { rows } = await db.query(
    `SELECT ${ITEM_COLUMNS} FROM item ${filter} ORDER BY ${order} LIMIT $${params.length + 1} OFFSET $${params.length + 2}`,
    [...params, perPage, (page - 1) * perPage],
  );
  return { data: rows, meta: { total: Number(counted.rows[0].total), page, per_page: perPage } };
}

async function getItem(db, id) {
  if (!/^\d+$/.test(id)) return null;
  const { rows } = await db.query(`SELECT ${ITEM_COLUMNS} FROM item WHERE id = $1`, [Number(id)]);
  return rows[0] || null;
}

/** Checks a new item's fields; the item, or an error message. */
function parseItem(body) {
  if (!body || typeof body !== 'object') return { error: 'expected an object' };
  const { name, category, price, in_stock: inStock } = body;
  if (typeof name !== 'string' || name.length === 0 || name.length > 255) return { error: 'name' };
  if (!Number.isInteger(category)) return { error: 'category' };
  if (!Number.isInteger(price)) return { error: 'price' };
  if (typeof inStock !== 'boolean') return { error: 'in_stock' };
  return { item: { name, category, price, in_stock: inStock } };
}

async function createItem(db, item) {
  const { rows } = await db.query(
    `INSERT INTO item (name, category, price, in_stock) VALUES ($1, $2, $3, $4) RETURNING ${ITEM_COLUMNS}`,
    [item.name, item.category, item.price, item.in_stock],
  );
  return rows[0];
}

function about(framework, version) {
  return `about: ${framework} ${version} on Node.js ${process.versions.node}, ${config.workers} processes, pg ${require('pg/package.json').version}, ${config.poolPerWorker} database connections each`;
}

module.exports = {
  config,
  setup,
  pool,
  can,
  apiUser,
  adminUser,
  login,
  token,
  newApiKey,
  listItems,
  getItem,
  parseItem,
  createItem,
  about,
  TOKEN_SECS,
};
