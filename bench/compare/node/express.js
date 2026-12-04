'use strict';
// The benchmark app on Express.

const path = require('node:path');
const express = require('express');
const app = require('./common');

function build(db) {
  const server = express();
  server.set('views', path.join(__dirname, 'views'));
  server.set('view engine', 'ejs');

  server.get('/bench/hello', (req, res) => {
    res.type('text/plain').send('hello');
  });

  server.post('/api/auth/token', express.json(), async (req, res) => {
    const user = await app.login(db, req.body?.username, req.body?.password);
    if (!user) return res.status(401).json({ error: 'wrong username or password' });
    res.json({ token: app.token(user), expires_in: app.TOKEN_SECS });
  });

  server.post('/api/auth/me/api-keys', express.json(), async (req, res) => {
    const user = await app.apiUser(db, req.headers);
    if (!user) return res.status(401).json({ error: 'log in first' });
    res.status(201).json(await app.newApiKey(db, user, req.body));
  });

  server.get('/api/item', async (req, res) => {
    const user = await app.apiUser(db, req.headers);
    if (!user) return res.status(401).json({ error: 'log in first' });
    if (!(await app.can(db, user, 'item:view'))) return res.status(403).json({ error: 'not allowed' });
    const page = await app.listItems(db, req.query);
    if (page.error) return res.status(400).json(page);
    res.json(page);
  });

  server.get('/api/item/:id', async (req, res) => {
    const user = await app.apiUser(db, req.headers);
    if (!user) return res.status(401).json({ error: 'log in first' });
    if (!(await app.can(db, user, 'item:view'))) return res.status(403).json({ error: 'not allowed' });
    const item = await app.getItem(db, req.params.id);
    if (!item) return res.status(404).json({ error: 'no such item' });
    res.json(item);
  });

  server.post('/api/item', express.json(), async (req, res) => {
    const user = await app.apiUser(db, req.headers);
    if (!user) return res.status(401).json({ error: 'log in first' });
    if (!(await app.can(db, user, 'item:add'))) return res.status(403).json({ error: 'not allowed' });
    const parsed = app.parseItem(req.body);
    if (parsed.error) return res.status(400).json(parsed);
    res.status(201).json(await app.createItem(db, parsed.item));
  });

  server.post('/admin/login', express.urlencoded({ extended: false }), async (req, res) => {
    const user = await app.login(db, req.body?.username, req.body?.password);
    if (!user || !user.is_staff) return res.status(401).send('wrong username or password');
    res.cookie('admin_token', app.token(user), { httpOnly: true, sameSite: 'strict', path: '/admin' });
    res.redirect(303, '/admin/');
  });

  server.get('/admin/item', async (req, res) => {
    const user = await app.adminUser(db, req.headers);
    if (!user) return res.redirect('/admin/login');
    if (!(await app.can(db, user, 'item:view'))) return res.status(403).send('not allowed');
    const page = await app.listItems(db, req.query);
    if (page.error) return res.status(400).send(page.error);
    res.render('admin', {
      user,
      items: page.data,
      total: page.meta.total,
      page: page.meta.page,
      pages: Math.max(1, Math.ceil(page.meta.total / page.meta.per_page)),
      q: req.query.q || '',
    });
  });

  return server;
}

module.exports = {
  name: 'Express',
  version: require('express/package.json').version,
  start(db, port, ready) {
    const server = build(db).listen(port, '127.0.0.1', ready);
    server.headersTimeout = app.config.headersTimeoutMs;
    server.requestTimeout = app.config.requestTimeoutMs;
    server.keepAliveTimeout = app.config.keepAliveTimeoutMs;
  },
};
