import { z } from 'zod';

export const MAX_SHARE_BYTES = 12 * 1024 * 1024;
const MAX_CONVERSATION_BYTES = 1024 * 1024;
const MAX_SETUP_BYTES = 512 * 1024;
export const MAX_SHARES_KEPT = 200;

const ID_ALPHABET = '0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz';
const ID_LENGTH = 12;
const UNBIASED_BYTE_LIMIT = 256 - (256 % ID_ALPHABET.length);
const SHARE_ID = new RegExp(`^[0-9A-Za-z]{${String(ID_LENGTH)}}$`);

export const SHARE_ENTITLEMENT = 'share';

const SETUP_KINDS = ['indicator', 'template', 'layout'] as const;
export type SetupKind = (typeof SETUP_KINDS)[number];
export type ShareKind = 'chart' | 'conversation' | SetupKind;

const JSON_BODY = 'application/json';
export type BodyType = typeof JSON_BODY;

const Title = z.string().trim().min(1).max(120);
const words = (max: number) => z.string().max(max);

const SharedWork = z.object({
  ns: words(40),
  label: words(200),
  meta: words(80).nullable(),
  failed: z.boolean(),
});
export type SharedWork = z.infer<typeof SharedWork>;

const EPISTEMIC_KINDS = ['measured', 'observed', 'hypothesis', 'interpretation'] as const;

const SharedBlock = z.object({
  kind: z.enum(EPISTEMIC_KINDS),
  title: words(200).nullable(),
  text: words(20_000),
  rows: z.array(z.tuple([words(200), words(200)])).max(100),
});
export type SharedBlock = z.infer<typeof SharedBlock>;

const SharedTurn = z.discriminatedUnion('role', [
  z.object({ role: z.literal('user'), text: words(20_000), files: z.int().min(0) }),
  z.object({
    role: z.literal('analyst'),
    work: z.array(SharedWork).max(300),
    workedMs: z.number().min(0).nullable(),
    answer: words(60_000),
    blocks: z.array(SharedBlock).max(40),
  }),
]);
export type SharedTurn = z.infer<typeof SharedTurn>;

const SharedConversation = z.object({
  v: z.literal(1),
  title: z.string(),
  amounts: z.boolean(),
  turns: z.array(SharedTurn).max(400),
});
export type SharedConversation = z.infer<typeof SharedConversation>;

const SetupLine = z.object({ label: words(80), value: words(200) });
export type SetupLine = z.infer<typeof SetupLine>;

const SetupDisplay = z.object({
  name: words(120),
  about: words(200),
  lines: z.array(SetupLine).max(100),
  parts: z.array(z.object({ name: words(120), lines: z.array(SetupLine).max(100) })).max(64),
  code: z.array(z.object({ name: words(120), code: words(100_000) })).max(8),
});
type SetupDisplay = z.infer<typeof SetupDisplay>;

const ConversationRequest = z.object({
  kind: z.literal('conversation'),
  title: Title,
  conversation: SharedConversation,
});

function setupRequest<K extends SetupKind>(kind: K) {
  return z.object({
    kind: z.literal(kind),
    title: Title,
    display: SetupDisplay,
    setup: z.looseObject({ kind: z.literal(kind) }),
  });
}

export const ShareRequest = z.discriminatedUnion('kind', [
  ConversationRequest,
  setupRequest('indicator'),
  setupRequest('template'),
  setupRequest('layout'),
]);
export type ShareRequest = z.infer<typeof ShareRequest>;

export const ConversationDocument = z.object({ conversation: SharedConversation });
export const SetupDocument = z.object({ display: SetupDisplay, setup: z.looseObject({ kind: z.enum(SETUP_KINDS) }) });
export type SetupDocument = z.infer<typeof SetupDocument>;

interface Shared {
  id: string;
  userId: string;
  title: string;
  createdAt: string;
}

type DocumentKind = Exclude<ShareKind, 'chart'>;
type RetiredChartShare = Shared & { kind: 'chart' };
export type DocumentShare = { [K in DocumentKind]: Shared & { kind: K; bodyType: BodyType } }[DocumentKind];
export type ConversationShare = Extract<DocumentShare, { kind: 'conversation' }>;
export type SetupShare = Extract<DocumentShare, { kind: SetupKind }>;
export type Share = RetiredChartShare | DocumentShare;

export interface ShareBody {
  bytes: Uint8Array;
  type: BodyType;
}

type Refusal = 'too_large';

export function bodyOf(request: ShareRequest): ShareBody | Refusal {
  switch (request.kind) {
    case 'conversation':
      return jsonBody({ conversation: request.conversation }, MAX_CONVERSATION_BYTES);
    case 'indicator':
    case 'template':
    case 'layout':
      return jsonBody({ display: request.display, setup: request.setup }, MAX_SETUP_BYTES);
  }
}

function jsonBody(document: object, max: number): ShareBody | Refusal {
  const bytes = new TextEncoder().encode(JSON.stringify(document));
  return bytes.byteLength > max ? 'too_large' : { bytes, type: JSON_BODY };
}

export function newShare(request: ShareRequest, shared: Shared): DocumentShare {
  return { ...shared, kind: request.kind, bodyType: JSON_BODY };
}

export interface StoredBody {
  body: ReadableStream | ArrayBuffer;
  type: string;
}

export interface ShareBodies {
  put(id: string, bytes: Uint8Array, type: BodyType): Promise<void>;
  get(id: string): Promise<StoredBody | null>;
  delete(id: string): Promise<void>;
}

export function r2Bodies(bucket: R2Bucket): ShareBodies {
  const key = (id: string) => `shares/${id}`;
  return {
    async put(id, bytes, type) {
      await bucket.put(key(id), bytes, { httpMetadata: { contentType: type } });
    },
    async get(id) {
      const object = await bucket.get(key(id));
      if (object === null) return null;
      return { body: object.body, type: object.httpMetadata?.contentType ?? 'application/octet-stream' };
    },
    async delete(id) {
      await bucket.delete(key(id));
    },
  };
}

export async function documentOf<T>(stored: StoredBody, schema: z.ZodType<T>): Promise<T | null> {
  const parsed = schema.safeParse(await new Response(stored.body).json().catch(() => null));
  return parsed.success ? parsed.data : null;
}

export function isShareId(id: string): boolean {
  return SHARE_ID.test(id);
}

export function isSetupKind(kind: ShareKind): kind is SetupKind {
  return (SETUP_KINDS as readonly string[]).includes(kind);
}

export function shareId(): string {
  let id = '';
  while (id.length < ID_LENGTH) {
    for (const byte of crypto.getRandomValues(new Uint8Array(ID_LENGTH * 2))) {
      if (byte >= UNBIASED_BYTE_LIMIT || id.length === ID_LENGTH) continue;
      id += ID_ALPHABET.charAt(byte % ID_ALPHABET.length);
    }
  }
  return id;
}

export function shareUrl(origin: string, id: string): string {
  return `${origin}/s/${id}`;
}
