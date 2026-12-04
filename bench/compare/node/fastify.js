'use strict';
// The benchmark app on Fastify, with response schemas, as Fastify recommends for speed.

const path = require('node:path');
const Fastify = require('fastify');
const app = require('./common');

const itemSchema = {
  type: 'object',
  properties: {
    id: { type: 'integer' },
    name: { type: 'string' },
    category: { type: 'integer' },
    price: { type: 'integer' },
    in_stock: { type: 'boolean' },
  },
};
const pageSchema = {
  type: 'object',
  properties: {
    data: { type: 'array', items: itemSchema },
    meta: {
      type: 'object',
      properties: { total: { type: 'integer' }, page: { type: 'integer' }, per_page: { type: 'integer' } },
    },
  },
};
const newItemSchema = {
  type: 'object',
  required: ['name', 'category', 'price', 'in_stock'],
  properties: {
    name: { type: 'string', minLength: 1, maxLength: 255 },
    category: { type: 'integer' },
    price: { type: 'integer' },
    in_stock: { type: 'boolean' },
  },
};

function build(db) {
  const server = Fastify({
    logger: false,
    requestTimeout: app.config.requestTimeoutMs,
    keepAliveTimeout: app.config.keepAliveTimeoutMs,
    // Types as declared: no turning "3" into 3.
    ajv: { customOptions: { coerceTypes: false } },
  });
  server.register(require('@fastify/formbody'));
  server.register(require('@fastify/view'), {
    engine: { ejs: require('ejs') },
    root: path.join(__dirname, 'views'),
    production: true,
  });

  server.get('/bench/hello', async (request, reply) => {
    reply.type('text/plain');
    return 'hello';
  });

  server.post('/api/auth/token', async (request, reply) => {
    const user = await app.login(db, request.body?.username, request.body?.password);
    if (!user) return reply.code(401).send({ error: 'wrong username or password' });
    return { token: app.token(user), expires_in: app.TOKEN_SECS };
  });

  server.post('/api/auth/me/api-keys', async (request, reply) => {
    const user = await app.apiUser(db, request.headers);
    if (!user) return reply.code(401).send({ error: 'log in first' });
    return reply.code(201).send(await app.newApiKey(db, user, request.body));
  });

  server.get('/api/item', { schema: { response: { 200: pageSchema } } }, async (request, reply) => {
    const user = await app.apiUser(db, request.headers);
    if (!user) return reply.code(401).send({ error: 'log in first' });
    if (!(await app.can(db, user, 'item:view'))) return reply.code(403).send({ error: 'not allowed' });
    const page = await app.listItems(db, request.query);
    if (page.error) return reply.code(400).send(page);
    return page;
  });

  server.get('/api/item/:id', { schema: { response: { 200: itemSchema } } }, async (request, reply) => {
    const user = await app.apiUser(db, request.headers);
    if (!user) return reply.code(401).send({ error: 'log in first' });
    if (!(await app.can(db, user, 'item:view'))) return reply.code(403).send({ error: 'not allowed' });
    const item = await app.getItem(db, request.params.id);
    if (!item) return reply.code(404).send({ error: 'no such item' });
    return item;
  });

  server.post(
    '/api/item',
    { schema: { body: newItemSchema, response: { 201: itemSchema } } },
    async (request, reply) => {
      const user = await app.apiUser(db, request.headers);
      if (!user) return reply.code(401).send({ error: 'log in first' });
      if (!(await app.can(db, user, 'item:add'))) return reply.code(403).send({ error: 'not allowed' });
      return reply.code(201).send(await app.createItem(db, request.body));
    },
  );

  server.post('/admin/login', async (request, reply) => {
    const user = await app.login(db, request.body?.username, request.body?.password);
    if (!user || !user.is_staff) return reply.code(401).send('wrong username or password');
    reply.header(
      'set-cookie',
      `admin_token=${app.token(user)}; HttpOnly; SameSite=Strict; Path=/admin`,
    );
    return reply.redirect('/admin/', 303);
  });

  server.get('/admin/item', async (request, reply) => {
    const user = await app.adminUser(db, request.headers);
    if (!user) return reply.redirect('/admin/login');
    if (!(await app.can(db, user, 'item:view'))) return reply.code(403).send('not allowed');
    const page = await app.listItems(db, request.query);
    if (page.error) return reply.code(400).send(page.error);
    return reply.view('admin.ejs', {
      user,
      items: page.data,
      total: page.meta.total,
      page: page.meta.page,
      pages: Math.max(1, Math.ceil(page.meta.total / page.meta.per_page)),
      q: request.query.q || '',
    });
  });

  return server;
}

module.exports = {
  name: 'Fastify',
  version: require('fastify/package.json').version,
  start(db, port, ready) {
    const server = build(db);
    server.listen({ port, host: '127.0.0.1' }).then(() => {
      server.server.headersTimeout = app.config.headersTimeoutMs;
      ready();
    });
  },
};
