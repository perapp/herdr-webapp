import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { PeerConnection, DISCONNECT_GRACE_MS, GATHER_TIMEOUT_MS, gatherIce, usableCandidates, watchConnection, type ConnectionState } from './peerConnection';
import { authTranscript, signalTranscript, sign, verify, saveComputer, listComputers, type Computer } from './peerCrypto';

vi.mock('./peerCrypto', async importOriginal => ({
  ...await importOriginal<typeof import('./peerCrypto')>(),
  sign: vi.fn(async () => 'browser-signature'),
  verify: vi.fn(async (_key: string, _text: string, signature: string) => signature === 'connector-signature'),
  saveComputer: vi.fn(async () => {}),
  listComputers: vi.fn(async () => [] as Computer[]),
}));
const services = vi.hoisted(() => [] as Array<{
  sessionId: string; ready: () => void; lost: () => void; close: ReturnType<typeof vi.fn>; hold: ReturnType<typeof vi.fn>;
}>);
vi.mock('./peerService', () => ({
  PeerService: class {
    close = vi.fn(); hold = vi.fn();
    constructor(_pc: unknown, _channel: unknown, public sessionId: string, public ready: () => void, public lost: () => void) {
      services.push(this);
    }
  },
}));

class Socket {
  static OPEN = 1;
  static instances: Socket[] = [];
  readyState = Socket.OPEN;
  sent: Array<Record<string, unknown>> = [];
  onopen?: () => void;
  onmessage?: (event: MessageEvent) => void;
  onerror?: () => void;
  onclose?: () => void;
  constructor(public url: URL) { Socket.instances.push(this); }
  send(data: string) { this.sent.push(JSON.parse(data)); }
  close = vi.fn(() => { this.readyState = 3; this.onclose?.(); });
  receive(data: object) { this.onmessage?.(new MessageEvent('message', { data: JSON.stringify(data) })); }
  signals() {
    return this.sent.filter(message => message.type === 'signal').map(message => ({
      sessionId: message.sessionId, ...JSON.parse(message.payload as string),
    }));
  }
}
class Peer extends EventTarget {
  static instances: Peer[] = [];
  connectionState = 'new';
  iceGatheringState = 'complete';
  localDescription?: RTCSessionDescriptionInit;
  constructor(public configuration: RTCConfiguration) { super(); Peer.instances.push(this); }
  createDataChannel = vi.fn(() => ({}));
  createOffer = vi.fn(async () => ({ type: 'offer' as const, sdp: 'local-sdp' }));
  setLocalDescription = vi.fn(async (description: RTCSessionDescriptionInit) => { this.localDescription = description; });
  setRemoteDescription = vi.fn(async (description: RTCSessionDescriptionInit) => { void description; });
  getStats = vi.fn(async () => new Map());
  close = vi.fn(() => { this.connectionState = 'closed'; this.dispatchEvent(new Event('connectionstatechange')); });
}
const computer: Computer = {
  machineId: 'machine', publicKey: 'pinned-connector-key',
  identity: { publicKey: 'browser-key', privateKey: {} as CryptoKey },
};
const origin = 'https://app.example.test';
const iceServers = [{ urls: ['turn:relay.example.test'], username: 'user', credential: 'password' }];
const connections: PeerConnection[] = [];
// Drain the serialized receive queue and its nested crypto/SDP promises without advancing retry timers.
async function flush() { for (let i = 0; i < 40; i++) await Promise.resolve(); }
function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>(done => { resolve = done; });
  return { promise, resolve };
}
function setup(forceTurn = false) {
  const states: ConnectionState[] = [];
  const connection = new PeerConnection({ computer }, state => states.push(state), forceTurn);
  connections.push(connection); connection.start();
  return { connection, states, socket: Socket.instances.at(-1)! };
}
async function join(socket: Socket, sessionId = 'session-1') {
  socket.receive({ type: 'challenge', nonce: 'relay-challenge' });
  socket.receive({ type: 'session', machineId: computer.machineId, sessionId });
  await flush();
}
function ice(socket: Socket, sessionId = 'session-1') { socket.receive({ type: 'ice', sessionId, iceServers, expiresAt: Math.floor(Date.now() / 1000) + 600 }); }
function signed(socket: Socket, body: object, seq = 1, sessionId = 'session-1', signature = 'connector-signature') {
  socket.receive({ type: 'signal', sessionId, payload: JSON.stringify({ kind: 'signed', seq, body: JSON.stringify(body), signature }) });
}
function accept(socket: Socket, sessionId = 'session-1') {
  signed(socket, { kind: 'accepted', protocolVersion: 1, version: '1.2.3' }, 1, sessionId);
}

beforeEach(() => {
  vi.useFakeTimers(); vi.clearAllMocks();
  vi.spyOn(Math, 'random').mockReturnValue(0);
  vi.stubGlobal('location', new URL(origin));
  vi.stubGlobal('WebSocket', Socket); vi.stubGlobal('RTCPeerConnection', Peer);
  Socket.instances = []; Peer.instances = []; services.length = 0;
});
afterEach(() => {
  connections.splice(0).forEach(connection => connection.stop());
  vi.useRealTimers(); vi.restoreAllMocks(); vi.unstubAllGlobals();
});

describe('PeerConnection signaling authentication and epochs', () => {
  it('persists signed native names only after ready and refreshes automatic names on reconnect', async () => {
    const { socket } = setup(); await join(socket); ice(socket);
    signed(socket, { kind: 'accepted', protocolVersion: 1, version: '1', computerName: 'native-laptop' });
    await flush(); expect(saveComputer).not.toHaveBeenCalled();
    services[0].ready(); await flush();
    expect(saveComputer).toHaveBeenLastCalledWith(expect.objectContaining({ name: 'native-laptop', reportedName: 'native-laptop' }));
    socket.onclose?.(); await vi.advanceTimersByTimeAsync(500);
    const retry = Socket.instances.at(-1)!; await join(retry, 'fresh'); ice(retry, 'fresh');
    signed(retry, { kind: 'accepted', protocolVersion: 1, version: '1', computerName: 'renamed-laptop' }, 1, 'fresh');
    await flush(); services.at(-1)!.ready(); await flush();
    expect(saveComputer).toHaveBeenLastCalledWith(expect.objectContaining({ name: 'renamed-laptop', reportedName: 'renamed-laptop' }));
  });
  it('preserves a stored custom name while updating the authenticated native name', async () => {
    vi.mocked(listComputers).mockResolvedValueOnce([{ ...computer, name: 'My laptop', reportedName: 'old-host' }]);
    const { socket } = setup(); await join(socket); ice(socket);
    signed(socket, { kind: 'accepted', protocolVersion: 1, version: '1', computerName: 'new-host' });
    await flush(); services[0].ready(); await flush();
    expect(saveComputer).toHaveBeenLastCalledWith(expect.objectContaining({ name: 'My laptop', reportedName: 'new-host' }));
  });
  it('carries authenticated current-session build only, and resets it on reconnect', async () => {
    const { socket, states } = setup(); await join(socket); ice(socket);
    const build = { version: 'native', revision: 'a'.repeat(40), commitDate: '2026-06-03T12:00:00Z', dirty: false };
    signed(socket, { kind: 'accepted', protocolVersion: 1, version: '1.2.3', build });
    await flush(); services[0].ready(); await flush();
    expect(states.filter(state => state.service).every(state => state.build?.revision === build.revision)).toBe(true);
    expect(saveComputer).toHaveBeenCalledWith(expect.not.objectContaining({ build: expect.anything() }));
    socket.onclose?.(); await vi.advanceTimersByTimeAsync(500);
    const retry = Socket.instances.at(-1)!; await join(retry, 'fresh'); ice(retry, 'fresh'); accept(retry, 'fresh');
    await flush(); services.at(-1)!.ready(); await flush();
    expect(states.at(-1)?.build).toEqual({ version: '1.2.3', revision: null, commitDate: null, dirty: null });
  });
  it('notifies revision checks only at live signaling open, not connected route updates', async () => {
    const opened = vi.fn(), states: ConnectionState[] = [];
    const connection = new PeerConnection({ computer }, state => states.push(state), false, opened);
    connections.push(connection); connection.start();
    const socket = Socket.instances.at(-1)!;
    socket.onopen?.(); expect(opened).toHaveBeenCalledOnce();
    await join(socket); ice(socket); accept(socket); await flush();
    services[0].ready(); await flush();
    expect(states.filter(state => state.service)).toHaveLength(2);
    expect(opened).toHaveBeenCalledOnce();
    socket.onclose?.(); socket.onopen?.(); expect(opened).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(500);
    const retry = Socket.instances.at(-1)!; retry.onopen?.(); expect(opened).toHaveBeenCalledTimes(2);
    connection.stop(); retry.onopen?.(); expect(opened).toHaveBeenCalledTimes(2);
  });
  it('uses main network routes and signed context while retaining authority-only browser Origin', async () => {
    vi.stubGlobal('location', new URL(origin + '/main/'));
    const { socket } = setup(); await join(socket); ice(socket); accept(socket); await flush();
    expect(socket.url.href).toBe(`${origin.replace('https:', 'wss:')}/main/relay/socket`);
    expect(location.origin).toBe(origin);
    const auth = socket.signals()[0];
    expect(sign).toHaveBeenCalledWith(computer.identity, authTranscript(origin + '/main', 'machine', 'session-1', 'browser-key', auth.nonce));
    expect(verify).toHaveBeenCalledWith(computer.publicKey, signalTranscript(origin + '/main', 'machine', 'session-1', 1, JSON.stringify({ kind: 'accepted', protocolVersion: 1, version: '1.2.3' })), 'connector-signature');
  });
  it('supports the minimum 30-second TURN lifetime without a one-second reconnect loop', async () => {
    const { socket } = setup(true); await join(socket); accept(socket);
    socket.receive({ type: 'ice', sessionId: 'session-1', iceServers, expiresAt: Math.floor(Date.now() / 1000) + 30 });
    await flush(); services[0].ready(); await flush();
    await vi.advanceTimersByTimeAsync(26_000); expect(Socket.instances).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(2_000); expect(Socket.instances).toHaveLength(2);
    expect(services[0].close).toHaveBeenCalledOnce();
  });
  it('renews expiring TURN through a fresh epoch without replaying operations', async () => {
    const { socket } = setup(true); await join(socket); ice(socket); accept(socket); await flush();
    services[0].ready(); await flush();
    await vi.advanceTimersByTimeAsync(539_000); expect(Socket.instances).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1_500); expect(services[0].close).toHaveBeenCalledOnce();
    expect(Socket.instances).toHaveLength(2); expect(Socket.instances[1].signals()).toHaveLength(0);
  });

  it('enterprise join names the browser key, and a relay refusal stops without a retry loop', async () => {
    const states: ConnectionState[] = [];
    const connection = new PeerConnection({ computer }, state => states.push(state), false, undefined, true);
    connections.push(connection); connection.start();
    const socket = Socket.instances.at(-1)!;
    await flush();
    socket.receive({ type: 'challenge', nonce: 'relay-challenge' });
    await flush();
    expect(socket.sent[0]).toEqual({ type: 'join', machineId: 'machine', browserKey: 'browser-key' });
    socket.receive({ type: 'error', message: 'invalid relay request', code: 'enterprise-owner-mismatch' });
    await flush();
    expect(states.at(-1)).toMatchObject({ status: 'Not your computer', denial: 'enterprise-owner-mismatch' });
    expect(socket.close).toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(Socket.instances).toHaveLength(1);
    // The ordinary relay keeps the v1 join and its generic retry behaviour.
    const plain = setup();
    await flush();
    plain.socket.receive({ type: 'challenge', nonce: 'relay-challenge' });
    await flush();
    expect(plain.socket.sent[0]).toEqual({ type: 'join', machineId: 'machine' });
    plain.socket.receive({ type: 'error', message: 'invalid relay request', code: 'unknown-code' });
    await flush();
    expect(plain.states.at(-1)?.denial).toBeUndefined();
    expect(plain.states.at(-1)?.status).toBe('Connection interrupted');
  });
  it('says the computer is busy when it refuses a fifth browser, and keeps retrying', async () => {
    const { socket, states } = setup();
    await flush();
    socket.receive({ type: 'challenge', nonce: 'relay-challenge' });
    await flush();
    socket.receive({ type: 'error', message: 'computer busy', code: 'computer-busy' });
    await flush();
    // The explanation alone ends nothing; the relay's `ended` does.
    expect(states.at(-1)?.status).not.toBe('Computer busy');
    socket.receive({ type: 'ended', sessionId: 'session' });
    await flush();
    expect(states.at(-1)?.status).toBe('Computer busy');
    expect(states.at(-1)?.error).toContain('four browsers');
    await vi.advanceTimersByTimeAsync(1_000);
    expect(Socket.instances).toHaveLength(2);
  });
  it('joins and signs session-bound resume authentication, but never offers before verified acceptance', async () => {
    const { socket, states } = setup();
    expect(socket.url.href).toBe(`${origin.replace('https:', 'wss:')}/relay/socket`);
    await join(socket); ice(socket); await flush();
    expect(socket.sent[0]).toEqual({ type: 'join', machineId: 'machine' });
    const auth = socket.signals()[0];
    expect(auth).toMatchObject({ sessionId: 'session-1', kind: 'auth', mode: 'resume', publicKey: 'browser-key', proof: 'browser-signature' });
    expect(sign).toHaveBeenCalledWith(computer.identity, authTranscript(origin, 'machine', 'session-1', 'browser-key', auth.nonce));
    expect(Peer.instances).toHaveLength(0);
    const verification = deferred<boolean>(); vi.mocked(verify).mockReturnValueOnce(verification.promise);
    accept(socket); await flush();
    expect(Peer.instances).toHaveLength(0);
    verification.resolve(true); await flush();
    expect(verify).toHaveBeenCalledWith(computer.publicKey, signalTranscript(origin, 'machine', 'session-1', 1, JSON.stringify({ kind: 'accepted', protocolVersion: 1, version: '1.2.3' })), 'connector-signature');
    expect(Peer.instances).toHaveLength(1);
    expect(socket.signals()[1]).toMatchObject({ kind: 'signed', seq: 1, body: JSON.stringify({ kind: 'offer', sdp: 'local-sdp' }) });
    expect(states.at(-1)?.status).toBe('Establishing private peer connection…');
    expect(saveComputer).not.toHaveBeenCalled();
  });

  it('rejects forged acceptance even when relay ICE is already available', async () => {
    const { socket, states } = setup(); await join(socket); ice(socket);
    signed(socket, { kind: 'accepted', protocolVersion: 1, version: 'forged', computerName: 'Forged hostname' }, 1, 'session-1', 'forged');
    await flush();
    expect(Peer.instances).toHaveLength(0); expect(socket.close).toHaveBeenCalledOnce();
    expect(states.at(-1)?.status).toBe('Connection interrupted');
    expect(saveComputer).not.toHaveBeenCalled();
  });

  it('requires session-authorized ICE after acceptance and uses its credentials and TURN policy', async () => {
    const { socket } = setup(true); await join(socket); accept(socket); await flush();
    expect(Peer.instances).toHaveLength(0);
    ice(socket); await flush();
    expect(Peer.instances[0].configuration).toEqual({ iceServers, iceTransportPolicy: 'relay' });
    expect(Peer.instances[0].createDataChannel).toHaveBeenCalledWith('herdr-control-v1', { ordered: true });
    expect(services[0].sessionId).toBe('session-1');
  });

  it('rejects ICE issued for a different session without creating an offer', async () => {
    const { socket, states } = setup(); await join(socket); accept(socket); await flush();
    ice(socket, 'other-session'); await flush();
    expect(Peer.instances).toHaveLength(0);
    expect(states.at(-1)?.status).toBe('Connection interrupted');
  });

  it('rejects a forged signed answer before applying any remote SDP', async () => {
    const { socket, states } = setup(); await join(socket); ice(socket); accept(socket); await flush();
    const peer = Peer.instances[0];
    signed(socket, { kind: 'answer', sdp: 'attacker-sdp' }, 2, 'session-1', 'forged'); await flush();
    expect(peer.setRemoteDescription).not.toHaveBeenCalled();
    expect(peer.close).toHaveBeenCalledOnce(); expect(services[0].close).toHaveBeenCalledOnce();
    expect(states.at(-1)?.status).toBe('Connection interrupted');
    expect(saveComputer).not.toHaveBeenCalled();
  });

  it('ignores an old async acceptance after retry has established a fresh session', async () => {
    const { socket, states } = setup(); await join(socket); ice(socket); await flush();
    const verification = deferred<boolean>(); vi.mocked(verify).mockReturnValueOnce(verification.promise);
    accept(socket); await flush(); socket.onerror?.();
    await vi.advanceTimersByTimeAsync(500);
    const next = Socket.instances[1]; await join(next, 'session-2'); ice(next, 'session-2'); accept(next, 'session-2'); await flush();
    const stateCount = states.length;
    verification.resolve(true); await flush();
    expect(states).toHaveLength(stateCount); expect(Peer.instances).toHaveLength(1);
    expect(services[0].sessionId).toBe('session-2'); expect(next.close).not.toHaveBeenCalled();
    expect(socket.signals()).toHaveLength(1);
  });

  it('discards a pending signed payload on disconnect and retries with new peers and sequence numbers', async () => {
    const { socket, states } = setup(); await join(socket);
    const pendingSignature = deferred<string>(); vi.mocked(sign).mockReturnValueOnce(pendingSignature.promise);
    ice(socket); accept(socket); await flush();
    const oldPeer = Peer.instances[0], oldService = services[0];
    socket.onerror?.();
    expect(oldPeer.close).toHaveBeenCalledOnce(); expect(oldService.close).toHaveBeenCalledOnce();
    expect(states.at(-1)?.error).toContain('not replayed');
    await vi.advanceTimersByTimeAsync(500);
    const next = Socket.instances[1]; await join(next, 'session-2');
    expect(next.signals()).toHaveLength(1); // Only fresh auth: no queued offer is replayed.
    ice(next, 'session-2'); accept(next, 'session-2'); await flush();
    expect(Peer.instances).toHaveLength(2); expect(services[1]).not.toBe(oldService);
    expect(next.signals()[1]).toMatchObject({ sessionId: 'session-2', kind: 'signed', seq: 1 });
    const sent = next.sent.length, stateCount = states.length;
    pendingSignature.resolve('stale-signature'); await flush();
    expect(socket.signals()).toHaveLength(1); expect(next.sent).toHaveLength(sent);
    expect(states).toHaveLength(stateCount); expect(next.close).not.toHaveBeenCalled();
    signed(next, { kind: 'answer', sdp: 'fresh-answer' }, 2, 'session-2'); await flush();
    expect(Peer.instances[1].setRemoteDescription).toHaveBeenCalledWith({ type: 'answer', sdp: 'fresh-answer' });
    expect(oldPeer.setRemoteDescription).not.toHaveBeenCalled();
  });
});

function change(peer: { connectionState: string; dispatchEvent(event: Event): boolean }, state: string) {
  peer.connectionState = state; peer.dispatchEvent(new Event('connectionstatechange'));
}
describe('ICE disconnected grace period', () => {
  function watched() {
    const pc = Object.assign(new EventTarget(), { connectionState: 'connected' });
    const lost = vi.fn(), steady = vi.fn();
    const stop = watchConnection(pc as unknown as RTCPeerConnection, lost, steady);
    return { pc, lost, steady, stop };
  }
  it('keeps the session when disconnected returns to connected in time', () => {
    const { pc, lost, steady } = watched();
    change(pc, 'disconnected'); expect(steady).toHaveBeenLastCalledWith(false);
    vi.advanceTimersByTime(DISCONNECT_GRACE_MS - 1); expect(lost).not.toHaveBeenCalled();
    change(pc, 'connected'); expect(steady).toHaveBeenLastCalledWith(true);
    vi.advanceTimersByTime(DISCONNECT_GRACE_MS * 2);
    expect(lost).not.toHaveBeenCalled(); expect(steady).toHaveBeenCalledTimes(2); expect(vi.getTimerCount()).toBe(0);
  });
  it('gives up after the grace period, which a repeated or checking state does not extend', () => {
    const { pc, lost, steady } = watched();
    change(pc, 'disconnected'); vi.advanceTimersByTime(DISCONNECT_GRACE_MS - 1);
    change(pc, 'connecting'); change(pc, 'disconnected'); expect(lost).not.toHaveBeenCalled();
    vi.advanceTimersByTime(1);
    expect(lost).toHaveBeenCalledOnce(); expect(steady.mock.calls).toEqual([[false]]);
  });
  it.each(['failed', 'closed'])('fails at once on %s, also during the grace period', state => {
    const direct = watched(); change(direct.pc, state);
    expect(direct.lost).toHaveBeenCalledOnce(); expect(direct.steady).not.toHaveBeenCalled();
    const waiting = watched(); change(waiting.pc, 'disconnected'); change(waiting.pc, state);
    expect(waiting.lost).toHaveBeenCalledOnce(); expect(vi.getTimerCount()).toBe(0);
  });
  it('clears its timer and listener on teardown', () => {
    const { pc, lost, stop } = watched();
    change(pc, 'disconnected'); stop();
    expect(vi.getTimerCount()).toBe(0);
    change(pc, 'failed'); vi.advanceTimersByTime(DISCONNECT_GRACE_MS);
    expect(lost).not.toHaveBeenCalled();
  });
  async function live() {
    const context = setup(); await join(context.socket); ice(context.socket); accept(context.socket); await flush();
    services[0].ready(); await flush();
    return { ...context, peer: Peer.instances[0], service: services[0] };
  }
  it('keeps the same service through a short interruption, flagged unsteady with input held', async () => {
    const { states, peer, service } = await live();
    const connected = states.at(-1)!; expect(connected.unsteady).toBeUndefined();
    change(peer, 'disconnected');
    expect(states.at(-1)).toEqual({ ...connected, unsteady: true }); expect(service.hold).toHaveBeenLastCalledWith(true);
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS - 1);
    change(peer, 'connected');
    expect(states.at(-1)).toEqual(connected); expect(service.hold).toHaveBeenLastCalledWith(false);
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS);
    expect(service.close).not.toHaveBeenCalled(); expect(Socket.instances).toHaveLength(1);
  });
  it('replaces the session when the interruption outlasts the grace period', async () => {
    const { states, peer, service } = await live();
    change(peer, 'disconnected'); expect(service.close).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS);
    expect(service.close).toHaveBeenCalledOnce(); expect(states.at(-1)?.service).toBeUndefined();
    expect(states.at(-1)?.error).toContain('not replayed');
    await vi.advanceTimersByTimeAsync(500); expect(Socket.instances).toHaveLength(2);
  });
  it('leaves no grace timer behind when stopped while waiting', async () => {
    const { connection, states, peer } = await live();
    change(peer, 'disconnected'); connection.stop();
    const count = states.length;
    await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS * 2);
    expect(states).toHaveLength(count); expect(Socket.instances).toHaveLength(1); expect(vi.getTimerCount()).toBe(0);
  });
});

describe('ICE gathering decision', () => {
  const host = 'a=candidate:1 1 udp 2122260223 192.0.2.10 54321 typ host generation 0';
  const reflexive = 'a=candidate:2 1 udp 1686052607 203.0.113.5 54321 typ srflx raddr 192.0.2.10 rport 54321';
  const relay = 'a=candidate:3 1 udp 41885439 198.51.100.7 50000 typ relay raddr 203.0.113.5 rport 54321';
  const sdp = (...lines: string[]) => ['v=0', 'm=application 9 UDP/DTLS/SCTP webrtc-datachannel', ...lines, 'a=end-of-candidates', ''].join('\r\n');
  function gathering(description?: string) {
    return Object.assign(new EventTarget(), { connectionState: 'new', iceGatheringState: 'gathering', localDescription: description === undefined ? null : { type: 'offer', sdp: description } });
  }
  it('recognises usable candidates, and only relay ones when TURN is forced', () => {
    expect(usableCandidates(undefined)).toBe(false);
    expect(usableCandidates(sdp())).toBe(false);
    expect(usableCandidates(sdp(host))).toBe(true);
    expect(usableCandidates(sdp(host, reflexive), true)).toBe(false);
    expect(usableCandidates(sdp(host, relay), true)).toBe(true);
    expect(usableCandidates(sdp(host).replace(/\r\n/g, '\n'))).toBe(true);
    // Not fooled by text elsewhere in the description.
    expect(usableCandidates(sdp('a=ice-options:trickle typ relay'), true)).toBe(false);
  });
  it('resolves on completion without waiting for the timeout', async () => {
    const pc = gathering(sdp());
    const done = gatherIce(pc as unknown as RTCPeerConnection);
    pc.iceGatheringState = 'complete'; pc.dispatchEvent(new Event('icegatheringstatechange'));
    await done; expect(vi.getTimerCount()).toBe(0);
  });
  it('offers the candidates gathered so far when gathering does not complete', async () => {
    const pc = gathering(sdp(host, reflexive));
    const settled = vi.fn();
    const done = gatherIce(pc as unknown as RTCPeerConnection).then(settled);
    await vi.advanceTimersByTimeAsync(GATHER_TIMEOUT_MS - 1); expect(settled).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1); await done; expect(settled).toHaveBeenCalledOnce();
  });
  it('rejects at the timeout when nothing usable was gathered', async () => {
    for (const [description, relayOnly] of [[sdp(), false], [undefined, false], [sdp(host, reflexive), true]] as const) {
      const rejected = expect(gatherIce(gathering(description) as unknown as RTCPeerConnection, relayOnly)).rejects.toThrow('ICE gathering timed out');
      await vi.advanceTimersByTimeAsync(GATHER_TIMEOUT_MS); await rejected;
    }
    const relayed = gatherIce(gathering(sdp(relay)) as unknown as RTCPeerConnection, true);
    await vi.advanceTimersByTimeAsync(GATHER_TIMEOUT_MS); await relayed;
  });
  it('still rejects when the peer closes while gathering', async () => {
    const pc = gathering(sdp(host));
    const rejected = expect(gatherIce(pc as unknown as RTCPeerConnection)).rejects.toThrow('Peer closed');
    change(pc, 'failed'); await rejected; expect(vi.getTimerCount()).toBe(0);
  });
});
