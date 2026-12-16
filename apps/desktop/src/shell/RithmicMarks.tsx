import { cx, Tooltip } from '@tessera/ui';
import { NOTICES_SETTING } from '../accounts/rithmicAttribution.ts';
import { rithmicLive } from '../accounts/connections.ts';
import { useConnections } from '../accounts/useConnections.ts';
import { openSettings } from '../areas/settings/store.ts';
import omneGrey from '../assets/rithmic/pbo-grey.svg';
import omneBlack from '../assets/rithmic/pbo_verysmall_black.png';
import rithmicBlack from '../assets/rithmic/TradingPlatformByRithmic-Black-HiRes.png';
import rithmicGrey from '../assets/rithmic/TradingPlatformByRithmic-Gray-HiRes.png';
import type { ThemeMode } from '../theme/resolve.ts';
import { useTheme } from '../theme/store.ts';

const RITHMIC = 'Trading Platform by Rithmic';
const OMNE = 'Powered by OMNE';

interface Mark {
  src: string;
  alt: string;
  size: string;
}

const RITHMIC_ARTWORK: Readonly<Record<ThemeMode, readonly Mark[]>> = {
  dark: [
    { src: rithmicGrey, alt: RITHMIC, size: 'h-5' },
    { src: omneGrey, alt: OMNE, size: 'h-3.5' },
  ],
  light: [
    { src: rithmicBlack, alt: RITHMIC, size: 'h-5' },
    { src: omneBlack, alt: OMNE, size: 'h-7.5 -my-2' },
  ],
};

const ROW = 'flex flex-none items-center gap-4';
const MARKS = `${ROW} border-l border-line px-3`;

function Marks() {
  const mode = useTheme((s) => s.resolved.mode);
  return RITHMIC_ARTWORK[mode].map((m) => (
    <img key={m.alt} src={m.src} alt={m.alt} className={cx('block w-auto', m.size)} />
  ));
}

export function RithmicAttribution({ className }: { className?: string }) {
  return (
    <div className={cx(ROW, className)} role="group" aria-label="Rithmic attribution">
      <Marks />
    </div>
  );
}

export function RithmicMarks({ opensNotices }: { opensNotices: boolean }) {
  const { rows } = useConnections();
  if (!rithmicLive(rows)) return null;
  if (!opensNotices) return <RithmicAttribution className={cx(MARKS, 'ml-auto')} />;
  return (
    <Tooltip content="Rithmic and OMNE notices" side="top">
      <button
        type="button"
        className={cx(MARKS, 'transition-colors duration-(--dur-press) hover:bg-raise focus-visible:bg-raise')}
        onClick={() => openSettings(NOTICES_SETTING)}
      >
        <Marks />
      </button>
    </Tooltip>
  );
}
