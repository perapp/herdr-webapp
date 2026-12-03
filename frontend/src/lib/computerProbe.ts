import { readObservation } from './computerGraph';
import type { GraphStatus, Observation } from './computerGraph';
import { PeerConnection } from './peerConnection';
import type { Computer } from './peerCrypto';

// Use the same pinned-key authentication as opening a workspace. The relay
// learns nothing new about native Core IDs or registrations.
export function probeComputer(computer: Computer, forceTurn: boolean, enterprise: boolean, signal: AbortSignal): Promise<{ status: GraphStatus; observed?: Observation }> {
  if (signal.aborted) return Promise.resolve({ status: 'unknown' });
  return new Promise(resolve => {
    let reading = false, finished = false;
    const finish = (status: GraphStatus, observed?: Observation) => {
      if (finished) return;
      finished = true;
      clearTimeout(timeout);
      signal.removeEventListener('abort', abort);
      peer.stop();
      resolve({ status, observed });
    };
    const peer = new PeerConnection({ computer }, next => {
      if (next.denial || next.error) { finish('unavailable'); return; }
      if (!next.service || reading) return;
      reading = true;
      // The control channel can be ready before Core's snapshot is. Follow
      // authenticated state until it is usable, without opening terminals.
      const events = next.service.events('/api/events');
      events.addEventListener('state', event => {
        try {
          const observed = readObservation(JSON.parse(event.data));
          if (observed) finish('connected', observed);
        } catch { /* Wait for another state or the deadline. */ }
      });
    }, forceTurn, undefined, enterprise, true);
    const abort = () => finish('unknown');
    const timeout = setTimeout(() => finish(reading ? 'reconnecting' : 'unavailable'), 20_000);
    signal.addEventListener('abort', abort, { once: true });
    peer.start();
  });
}
