const SEEK_STEP: Record<string, number> = { ArrowRight: 1, ArrowDown: 1, ArrowLeft: -1, ArrowUp: -1 };

function setUpSeek(root: HTMLElement): void {
  const tabs = [...root.querySelectorAll<HTMLButtonElement>('[role="tab"]')];

  const show = (index: number, focus: boolean): void => {
    tabs.forEach((tab, i) => {
      const on = i === index;
      tab.setAttribute('aria-selected', String(on));
      tab.tabIndex = on ? 0 : -1;
      document.getElementById(tab.getAttribute('aria-controls') ?? '')?.classList.toggle('on', on);
      const caption = document.getElementById(tab.dataset.caption ?? '');
      if (caption) caption.hidden = !on;
    });
    if (focus) tabs[index]?.focus();
  };

  tabs.forEach((tab, i) => {
    tab.addEventListener('click', () => show(i, false));
    tab.addEventListener('keydown', (e) => {
      const step = SEEK_STEP[e.key];
      const next =
        step !== undefined
          ? (i + step + tabs.length) % tabs.length
          : e.key === 'Home'
            ? 0
            : e.key === 'End'
              ? tabs.length - 1
              : undefined;
      if (next === undefined) return;
      e.preventDefault();
      show(next, true);
    });
  });
}

document.querySelectorAll<HTMLElement>('[data-seek]').forEach(setUpSeek);
