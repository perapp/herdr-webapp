import { afterEach, describe, expect, it } from 'vitest';
import { disconnectedTransport, onTransportChange, setApplicationTransport, transportLive } from './transport';
import type { ApplicationTransport } from './transport';

const service = (): ApplicationTransport => ({ ...disconnectedTransport });

describe('transport replacement', () => {
  afterEach(() => setApplicationTransport(undefined));

  it('is live for direct access and for a connected computer, not while it reconnects', () => {
    expect(transportLive()).toBe(true);
    setApplicationTransport(disconnectedTransport);
    expect(transportLive()).toBe(false);
    setApplicationTransport(service());
    expect(transportLive()).toBe(true);
  });

  it('notifies once per actual change and stops after unsubscribing', () => {
    let changes = 0;
    const stop = onTransportChange(() => { changes++; });
    setApplicationTransport(disconnectedTransport);
    // Repeated interim connection states must not restart a kept workspace.
    setApplicationTransport(disconnectedTransport);
    expect(changes).toBe(1);
    setApplicationTransport(service());
    expect(changes).toBe(2);
    stop();
    setApplicationTransport(disconnectedTransport);
    expect(changes).toBe(2);
  });
});
