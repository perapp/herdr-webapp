import { sanitizeComputerName } from './peerCrypto';
import { record } from './schema';

export type GraphStatus = 'connected' | 'reconnecting' | 'unavailable' | 'unknown';
export interface CoreLink { id: string; name: string; status: GraphStatus; detail: string }
export interface Observation { coreId?: string; links: CoreLink[] }
export interface GraphComputer { id: string; name: string; href: string; status: GraphStatus; observed?: Observation }
export interface GraphNode { key: string; name: string; href?: string; status: GraphStatus; detail?: string }
interface GraphEdge { source: string; target: string; status: GraphStatus; detail: string; alias: string }
export const statusLabel: Record<GraphStatus, string> = {
  connected: 'Connected', reconnecting: 'Connecting…', unavailable: 'Unavailable', unknown: 'Not checked',
};
function identity(value: unknown): string | undefined {
  return typeof value === 'string' && value.length > 0 && value.length <= 160 ? value : undefined;
}
export function readObservation(value: unknown): Observation | undefined {
  if (!record(value) || value.connected !== true || value.metadataReady === false || !Array.isArray(value.machines)) return;
  const coreId = record(value.core) ? identity(value.core.id) : undefined;
  const links: CoreLink[] = [];
  const seen = new Set<string>();
  for (const raw of value.machines.slice(0, 100)) {
    if (!record(raw)) continue;
    const id = identity(raw.id);
    if (!id || seen.has(id) || id === coreId) continue;
    seen.add(id);
    const name = sanitizeComputerName(raw.name) || sanitizeComputerName(raw.host) || 'Remote computer';
    const details: Record<string, [GraphStatus, string]> = {
      connected: ['connected', 'Connected'], connecting: ['reconnecting', 'Connecting…'],
      unreachable: ['unavailable', 'Unreachable'], needs_login: ['unavailable', 'Needs sign-in'],
      needs_update: ['unavailable', 'Needs update'],
    };
    const [status, detail] = typeof raw.state === 'string' && Object.hasOwn(details, raw.state)
      ? details[raw.state] : ['unknown', 'Status unknown'] as const;
    links.push({ id, name, status, detail });
  }
  return { coreId, links };
}

export function computerGraph(computers: GraphComputer[]) {
  const nodes: GraphNode[] = [];
  const edges: GraphEdge[] = [];
  const coreNodes = new Map<string, GraphNode>();
  const paired = new Map<string, GraphNode>();
  for (const computer of computers) {
    const node: GraphNode = { key: 'paired:' + computer.id, name: computer.name, href: computer.href, status: computer.status };
    nodes.push(node); paired.set(computer.id, node);
    const id = computer.observed?.coreId;
    if (id && !coreNodes.has(id)) coreNodes.set(id, node);
  }
  for (const computer of computers) {
    const source = paired.get(computer.id)!;
    for (const link of computer.observed?.links ?? []) {
      const status = computer.status === 'connected' ? link.status : 'unknown';
      const detail = status === 'unknown' ? 'Status unknown' : link.detail;
      let target = coreNodes.get(link.id);
      if (!target) {
        target = { key: 'core:' + link.id, name: link.name, status, detail };
        coreNodes.set(link.id, target); nodes.push(target);
      } else if (!target.href && (status === 'connected' || target.status === 'unknown')) {
        target.status = status; target.detail = detail;
      }
      edges.push({ source: source.key, target: target.key, alias: link.name, status, detail });
    }
  }
  return { nodes, edges, names: new Map(nodes.map(node => [node.key, node.name])) };
}

/** Give overlapping directed links separate tracks; non-overlapping links reuse tracks. */
export function graphTracks(graph: ReturnType<typeof computerGraph>) {
  const indexes = new Map(graph.nodes.map((node, i) => [node.key, i]));
  const ends: number[] = [];
  const links = graph.edges.map(edge => ({ ...edge, from: indexes.get(edge.source)!, to: indexes.get(edge.target)! }))
    .filter(edge => edge.from !== edge.to)
    .sort((a, b) => Math.min(a.from, a.to) - Math.min(b.from, b.to))
    .map(edge => {
      const start = Math.min(edge.from, edge.to);
      let track = ends.findIndex(end => end < start);
      if (track < 0) track = ends.length;
      ends[track] = Math.max(edge.from, edge.to);
      return { ...edge, track };
    });
  return { links, tracks: ends.length };
}
