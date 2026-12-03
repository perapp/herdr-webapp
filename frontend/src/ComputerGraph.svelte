<script lang="ts">
  import { tick } from 'svelte';
  import { computerGraph, graphTracks, statusLabel } from './lib/computerGraph';
  import type { GraphComputer } from './lib/computerGraph';
  let { computers, choose, refresh, refreshing }: {
    computers: GraphComputer[]; choose: (id: string) => void; refresh: () => void; refreshing: boolean;
  } = $props();
  const id = $props.id();
  const graph = $derived(computerGraph(computers));
  const routing = $derived(graphTracks(graph));
  let rows = $state<HTMLOListElement>();
  let points = $state<number[]>([]);
  let height = $state(0);
  $effect(() => {
    const count = graph.nodes.length;
    const list = rows;
    if (!list || !count) return;
    let active = true;
    const measure = () => {
      if (!active) return;
      const rect = list.getBoundingClientRect();
      height = rect.height;
      points = Array.from(list.children, row => {
        const bounds = row.firstElementChild!.getBoundingClientRect();
        return bounds.top - rect.top + bounds.height / 2;
      });
    };
    const observer = new ResizeObserver(measure);
    void tick().then(() => {
      if (active) {
        observer.observe(list);
        for (const row of list.children) observer.observe(row);
        measure();
      }
    });
    return () => { active = false; observer.disconnect(); };
  });
  const gutter = $derived(routing.tracks ? Math.min(20 + 10 * routing.tracks, 88) : 0);
</script>

<section class="graph" aria-label="Computer connections" data-testid="computer-graph">
  <header>
    <div><strong>Core connections</strong><small>Arrows point to the computer being reached.</small></div>
    <button class="quiet" onclick={refresh} disabled={refreshing}>{refreshing ? 'Checking…' : 'Refresh'}</button>
  </header>
  <div class="topology" style:--gutter={gutter + 'px'}>
    {#if gutter && height && points.length === graph.nodes.length}
      <svg class="edges" width={gutter} {height} aria-hidden="true">
        <defs>
          {#each ['connected', 'reconnecting', 'unavailable', 'unknown'] as status (status)}
            <marker id={id + '-' + status} class="graph-link" data-link={status} markerWidth="7" markerHeight="7" refX="6" refY="3.5" orient="auto" markerUnits="userSpaceOnUse">
              <path d="M 0 0 L 7 3.5 L 0 7 z" fill="currentColor"/>
            </marker>
          {/each}
        </defs>
        {#each routing.links as edge (edge.source + '→' + edge.target)}
          {@const direction = Math.sign(edge.to - edge.from)}
          {@const from = points[edge.from] + direction * 5}
          {@const to = points[edge.to] + direction * 5}
          {@const track = Math.max(2, gutter - 12 - (edge.track + 1) * (gutter - 18) / routing.tracks)}
          <path class="graph-link edge" data-link={edge.status} data-testid="core-edge"
            d={`M ${gutter} ${from} H ${track} V ${to} H ${gutter - 1}`}
            marker-end={`url(#${id}-${edge.status})`}/>
        {/each}
      </svg>
    {/if}
    <ol bind:this={rows} aria-label="Computers" data-testid="remembered-computers">
      {#each graph.nodes as node (node.key)}
        <li>
          {#snippet label()}
            <span class="node-icon" aria-hidden="true">{node.href ? '>_' : '↳'}</span>
            <span class="node-label">
              <strong>{node.name}</strong>
              <span class="graph-link status" data-link={node.status} title={node.href ? 'Browser access via the connector' : 'Connection reported by a Core'}>{node.detail || statusLabel[node.status]}</span>
            </span>
            {#if node.href}<span class="open" aria-hidden="true">→</span>{/if}
          {/snippet}
          {#if node.href}
            <a class="node" data-testid="open-computer" href={node.href} onclick={event => {
              if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.button !== 0) return;
              event.preventDefault(); choose(node.key.slice('paired:'.length));
            }}>{@render label()}</a>
          {:else}
            <div class="node remote" data-testid="core-only-computer">{@render label()}</div>
          {/if}
        </li>
      {/each}
    </ol>
  </div>
  {#if !graph.edges.length}<p>No Core links reported by the computers checked so far.</p>
  {:else}
    <details><summary>Core link details</summary><ul aria-label="Directed links">
      {#each graph.edges as edge (edge.source + '→' + edge.target)}
        <li>{graph.names.get(edge.source)} → {graph.names.get(edge.target)}
          {#if edge.alias !== graph.names.get(edge.target)}<small> ({edge.alias})</small>{/if}
          <span class="graph-link" data-link={edge.status}> · {edge.detail}</span>
        </li>
      {/each}
    </ul></details>
  {/if}
</section>

<style>
  .graph { margin: 0 0 18px; border-block: 1px solid var(--line); padding-block: 8px; }
  header { display: flex; justify-content: space-between; align-items: center; gap: 8px; margin-bottom: 8px; }
  header small { display: block; color: var(--muted); margin-top: 3px; }
  header button { min-height: 44px; flex-shrink: 0; }
  .topology { position: relative; padding-inline-start: var(--gutter); }
  .edges { position: absolute; inset-block-start: 0; inset-inline-start: 0; overflow: visible; pointer-events: none; }
  .edge { stroke: currentColor; fill: none; stroke-width: 1.5; stroke-linejoin: round; }
  .edge:not([data-link=connected]) { stroke-dasharray: 4 3; }
  ol { list-style: none; display: grid; gap: 8px; margin: 0; padding: 0; }
  .node { display: flex; align-items: center; gap: 10px; min-height: 54px; padding: 8px 10px; border: 1px solid var(--line); border-radius: 6px; background: var(--panel); color: var(--bright); text-decoration: none; }
  a.node:hover, a.node:focus-visible { border-color: var(--teal); }
  a.node:focus-visible { outline: 2px solid var(--teal); outline-offset: -2px; }
  .node-label { display: grid; gap: 3px; min-width: 0; flex: 1; }
  .node-label strong { overflow-wrap: anywhere; }
  .node-icon, .open { color: var(--teal); flex-shrink: 0; font: 600 1rem ui-monospace, monospace; }
  .remote { background: transparent; border-style: dashed; }
  .remote .node-icon { color: var(--muted); }
  .status { font-size: .85rem; }
  .graph-link[data-link=unknown] { color: var(--muted); }
  .graph-link[data-link=unavailable] { color: var(--error); }
  p, details { margin: 8px 0 0; color: var(--muted); font-size: .85rem; }
  summary { min-height: 44px; padding-block: 10px; cursor: pointer; }
  ul { margin: 0 0 6px; padding-inline-start: 20px; }
</style>
