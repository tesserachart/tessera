#!/usr/bin/env bun
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { downloads } from '../../../../packages/ui/src/downloads.ts';
import { createApp } from '../../../../apps/cloud/src/app.ts';
import { sessions } from '../../../../apps/cloud/src/session.ts';
import { shareId } from '../../../../apps/cloud/src/shares.ts';
import { store } from '../../../../apps/cloud/src/store.ts';
import type { AuthorizeRequest } from '../../../../apps/cloud/src/identity.ts';
import { database, FakeIdentity, FakeMailer, MemoryBodies } from '../../../../apps/cloud/test/support.ts';

const [portArg = '0'] = process.argv.slice(2);

const TESTER = { subject: 'idp_tester', email: 'tester@example.test', emailVerified: true, name: 'Paper Tester' };

class SignsInAtOnce extends FakeIdentity {
  override authorizeUrl({ redirectUri, state }: AuthorizeRequest) {
    const url = new URL(redirectUri);
    url.searchParams.set('code', 'tester');
    url.searchParams.set('state', state);
    return url.toString();
  }
}

const ui = (path: string) => resolve(import.meta.dirname, '../../../../packages/ui', path);
const font = (path: string) => new Uint8Array(readFileSync(ui(path))).buffer;
const ASSETS = {
  'instrument-sans.woff2': { body: font('fonts/InstrumentSans-VF.woff2'), type: 'font/woff2' },
  'instrument-serif.woff2': { body: font('fonts/InstrumentSerif-Regular.woff2'), type: 'font/woff2' },
  'wordmark.svg': { body: readFileSync(ui('brand/wordmark-text.svg'), 'utf8'), type: 'image/svg+xml' },
};

const { db } = await database();
const bodies = new MemoryBodies();

const PNG = Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

async function chartSharedBefore(): Promise<string> {
  const id = shareId();
  const at = new Date().toISOString();
  await db.batch([
    db
      .prepare(`INSERT INTO users (id, subject, email, name, created_at, seen_at) VALUES ('u_before', 'idp_before', 'before@example.test', NULL, ?1, ?1)`)
      .bind(at),
    db
      .prepare(
        `INSERT INTO shares (id, user_id, kind, title, body_type, width, height, created_at)
         VALUES (?1, 'u_before', 'chart', 'NQZ6 · 5m', 'image/png', 8, 1, ?2)`,
      )
      .bind(id, at),
  ]);
  bodies.kept.set(id, { bytes: PNG, type: 'image/png' });
  return id;
}

const chartBefore = await chartSharedBefore();

const app = createApp(() => ({
  identity: new SignsInAtOnce({ tester: TESTER }),
  store: store(db),
  sessions: sessions('stand-in-session-secret-0123456789abcdef'),
  mailer: new FakeMailer(),
  issues: null,
  shares: bodies,
  site: { url: 'https://site.test', downloads: downloads('', []) },
  assets: ASSETS,
  now: () => new Date(),
}));

const cloud = Bun.serve({
  hostname: '127.0.0.1',
  port: Number(portArg),
  fetch: (request) => app.fetch(request),
});

const origin = `http://127.0.0.1:${String(cloud.port)}`;
console.info(JSON.stringify({ cloud: origin, tester: TESTER.email, chartBefore: `${origin}/s/${chartBefore}` }));
