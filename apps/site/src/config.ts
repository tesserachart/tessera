import { RELEASE_DOWNLOADS, PLATFORM_NAMES, publishedPlatforms } from '@tessera/ui/downloads';

export const UPDATES_URL: string = import.meta.env.PUBLIC_UPDATES_URL ?? '';
export const PLATFORMS = publishedPlatforms(import.meta.env.PUBLIC_PLATFORMS ?? 'mac');

const names = PLATFORMS.map((p) => PLATFORM_NAMES[p]);
export const ON_PLATFORMS =
  names.length <= 1 ? names.join('') : `${names.slice(0, -1).join(', ')} and ${names.at(-1)!}`;

export const ENTITY = 'Individual Entrepreneur NICOLAS NOUR GOMEZ TOUA';
const ENTITY_ID = '305891121';
export const ENTITY_ADDRESS = 'Zakaria Paliashvili St. 41, Vake, Tbilisi, Georgia';
export const ENTITY_FULL = `${ENTITY}, registered in Georgia with identification number ${ENTITY_ID}, ${ENTITY_ADDRESS}`;

export const DOWNLOAD_META =
  PLATFORMS.length === 1
    ? `Free, open-source alpha · ${ON_PLATFORMS} · ${RELEASE_DOWNLOADS.find((d) => d.platform === PLATFORMS[0])!.meta}`
    : `Free, open-source alpha · ${ON_PLATFORMS}`;

export const DISCORD_URL = 'https://discord.gg/gQYfRPUMCc';

export const SECTIONS = [
  { id: 'order-flow', name: 'Order flow' },
  { id: 'analyst', name: 'Analyst' },
  { id: 'limits', name: 'Risk limits' },
  { id: 'research', name: 'Research' },
] as const;

export const NAME = 'Tessera';
export const HEADLINE = 'We built a free order flow desk and put your own AI in it.';
export const PAGE_TITLE = 'Free order flow desk with your own AI';

export const DESCRIPTION = `Tessera is a free, open-source order flow desk for ${ON_PLATFORMS}. It has footprint and volume profile charts, a Rithmic ladder, a trade copier, research and a journal. Your own Claude Code or Codex runs the analyst.`;

export { CONTACT_EMAIL, LEGAL_UPDATED } from '@tessera/ui/legal';
