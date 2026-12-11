import type { Command } from '../commands/registry.ts';
import { SHARE_KEY } from '../shell/keys.ts';
import { activeChartTarget } from '../workspace/controller.ts';
import { askForSharedLink } from './open.ts';
import { copyChartPicture } from './store.ts';

const COPY_CHART_PICTURE = 'chart.copyPicture';
const OPEN_SHARED_LINK = 'share.openLink';

export function copyChartPictureCommand(): Command {
  return {
    id: COPY_CHART_PICTURE,
    title: 'Copy chart picture…',
    group: 'Chart',
    keywords: ['picture', 'screenshot', 'image', 'copy', 'clipboard', 'export', 'share'],
    shortcut: SHARE_KEY,
    when: () => activeChartTarget() !== null,
    run: () => {
      const target = activeChartTarget();
      if (target) void copyChartPicture(target);
    },
  };
}

export function openSharedLinkCommand(): Command {
  return {
    id: OPEN_SHARED_LINK,
    title: 'Open a shared link…',
    group: 'General',
    keywords: ['share', 'link', 'paste', 'import', 'indicator', 'template', 'workspace', 'add'],
    run: askForSharedLink,
  };
}
