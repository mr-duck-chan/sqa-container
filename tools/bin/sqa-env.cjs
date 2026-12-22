#!/usr/bin/env node
// Run a program with the variables of the project's .env.sqa, which SQA passes whole in SQA_ENV.
const { spawnSync } = require('node:child_process');
const { parseEnv } = require('node:util');

const { SQA_ENV, ...env } = process.env;
const [program, ...args] = process.argv.slice(2);
const { status, error } = spawnSync(program, args, { stdio: 'inherit', env: { ...env, ...parseEnv(SQA_ENV) } });
if (error) throw error;
process.exit(status ?? 1);
