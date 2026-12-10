/// <reference types="astro/client" />

interface ImportMetaEnv {
  readonly PUBLIC_UPDATES_URL?: string;
  readonly PUBLIC_PLATFORMS?: string;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
