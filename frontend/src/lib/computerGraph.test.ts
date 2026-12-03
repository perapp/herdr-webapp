import { describe, expect, it } from 'vitest';
import { computerGraph, graphTracks, readObservation } from './computerGraph';

const report = (id: string, machines: unknown[]) => readObservation({ connected: true, metadataReady: true, core: { id }, machines })!;
const paired = (id: string, observed?: ReturnType<typeof report>) => ({
  id, name: id, href: '/connections/' + id, status: 'connected' as const, observed,
});
describe('Core connection graph', () => {
  it('uses stable Core IDs, not matching names, and never invents reverse or transitive links', () => {
    const graph = computerGraph([
      paired('laptop', report('id-1', [{ id: 'id-2', name: 'workstation', state: 'connected' }])),
      paired('desktop', report('id-2', [{ id: 'id-3', name: 'laptop', state: 'needs_login' }])),
    ]);
    expect(graph.nodes.map(node => node.key)).toEqual(['paired:laptop', 'paired:desktop', 'core:id-3']);
    expect(graph.edges).toMatchObject([
      { source: 'paired:laptop', target: 'paired:desktop', status: 'connected' },
      { source: 'paired:desktop', target: 'core:id-3', status: 'unavailable', detail: 'Needs sign-in' },
    ]);
    expect(graph.nodes[2].href).toBeUndefined();
  });

  it('retains failed sources’ known edges without implying they still work', () => {
    const graph = computerGraph([
      { ...paired('laptop', report('id-1', [{ id: 'id-2', state: 'connected' }])), status: 'unavailable' },
    ]);
    expect(graph.edges[0].status).toBe('unknown');
    expect(graph.nodes[1].status).toBe('unknown');
    expect(readObservation({ connected: false, machines: [] })).toBeUndefined();
    expect(readObservation({ connected: true, metadataReady: false, machines: [] })).toBeUndefined();
  });

  it('keeps both directions in a cycle on separate tracks', () => {
    const graph = computerGraph([
      paired('a', report('a', [{ id: 'b', state: 'connecting' }])),
      paired('b', report('b', [{ id: 'a', state: 'connected' }])),
    ]);
    const result = graphTracks(graph);
    expect(result.tracks).toBe(2);
    expect(result.links).toMatchObject([{ from: 0, to: 1, track: 0 }, { from: 1, to: 0, track: 1 }]);
  });
});
