import type { ConnectionPhase, ProviderHealth } from '@tessera/protocol';
import type { VoiceLineId } from './voice/lines.ts';

const WATCHED: ReadonlySet<ProviderHealth['kind']> = new Set(['broker', 'market_data']);

type Link = 'up' | 'lost' | 'off' | 'unsure';

function phaseLink(phase: ConnectionPhase): Link {
  switch (phase.state) {
    case 'live':
      return 'up';
    case 'connecting':
      return 'unsure';
    case 'stopped':
      return 'off';
    case 'reconnecting':
    case 'waiting':
    case 'logged_out':
    case 'taken_over':
    case 'refused':
    case 'unreachable':
      return 'lost';
  }
}

function statusLink(status: ProviderHealth['status']): Link {
  switch (status) {
    case 'ok':
    case 'degraded':
      return 'up';
    case 'down':
      return 'lost';
    case 'disconnected':
    case 'disabled':
      return 'off';
    case 'unknown':
      return 'unsure';
  }
}

function linkOf(p: Pick<ProviderHealth, 'status' | 'connection' | 'accounts'>): Link {
  const own = p.connection ? phaseLink(p.connection) : statusLink(p.status);
  return p.accounts && phaseLink(p.accounts) === 'lost' && own !== 'off' ? 'lost' : own;
}

export class ConnectionSoundTracker {
  private readonly link = new Map<string, Link>();
  private readonly lost = new Set<string>();
  private active = false;

  activate(): void {
    this.active = true;
  }

  reset(): void {
    this.link.clear();
    this.lost.clear();
  }

  restart(): void {
    this.reset();
    this.active = false;
  }

  see(providers: readonly ProviderHealth[], seq: number): VoiceLineId | null {
    const live = this.active && seq > 0;
    let lost = false;
    let restored = false;
    const here = new Set<string>();
    for (const p of providers) {
      if (!WATCHED.has(p.kind)) continue;
      here.add(p.providerId);
      const prev = this.link.get(p.providerId);
      const now = linkOf(p);
      this.link.set(p.providerId, now);
      if (prev === 'up' && now === 'lost') {
        if (live) {
          this.lost.add(p.providerId);
          lost = true;
        }
      } else if (now === 'up' && this.lost.delete(p.providerId)) restored = true;
      else if (now === 'off') this.lost.delete(p.providerId);
    }
    for (const id of this.link.keys())
      if (!here.has(id)) {
        this.link.delete(id);
        this.lost.delete(id);
      }
    if (lost) return 'connection_lost';
    return restored ? 'connection_restored' : null;
  }
}
