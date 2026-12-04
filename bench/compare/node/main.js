'use strict';
// Starts the benchmark app on Express or Fastify (`node main.js express`), one process per
// CPU with Node's cluster module, as Node apps run in production. Prints `listening on
// <address>` once every worker listens, which is what the benchmark runner waits for.

const cluster = require('node:cluster');
const app = require('./common');

const framework = require(`./${process.argv[2] || 'express'}.js`);

if (cluster.isPrimary) {
  (async () => {
    await app.setup();
    let listening = 0;
    cluster.on('message', (worker, message) => {
      if (message === 'listening' && ++listening === app.config.workers) {
        console.log(app.about(framework.name, framework.version));
        console.log(`listening on http://127.0.0.1:${app.config.port}`);
      }
    });
    cluster.on('exit', (worker, code) => {
      if (code !== 0) {
        console.error(`a worker stopped (${code})`);
        process.exit(1);
      }
    });
    for (let i = 0; i < app.config.workers; i++) cluster.fork();
  })().catch((error) => {
    console.error(error);
    process.exit(1);
  });
  for (const signal of ['SIGTERM', 'SIGINT']) process.on(signal, () => process.exit(0));
} else {
  framework.start(app.pool(), app.config.port, () => process.send('listening'));
}
