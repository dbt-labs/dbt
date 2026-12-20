import { type ReactNode, useCallback, useEffect, useRef, useState } from 'react';
import { useMeasure } from '@uidotdev/usehooks';
import { Background, ConnectionMode, ReactFlow, useReactFlow } from '@xyflow/react';

import { useHydrateLineageStore } from '../../hooks/useHydrateLineageStore';
import { useLayoutWhenMeasured } from '../../hooks/useLayoutWhenMeasured';
import { fqnFromUniqueId } from '../../hooks/useLineageData';
import { useTheme } from '../../hooks/useTheme';
import {
  useLineageFlow,
  useLineageStatus,
  useLineageStore,
} from '../../stores/lineageStore';
import { isProjectLineageRoot } from '../../utils/projectLineage';
import { Spinner } from '../ui/Spinner';
import { UNSUPPORTED_SURFACE_MESSAGE } from '../ui/UnsupportedSurfaceMessage';
import { DagBottomBar } from './DagBottomBar';
import { DagGroupsView } from './DagGroupsView';
import { DagHopBar } from './DagHopBar';
import { DagMinimapPanel } from './DagMinimapPanel';
import { DAG_NODE_TYPES, type DagNodeData } from './DagNode';

export type DagHops = { upstream: number; downstream: number };

/** The hop depths, for a caller that keeps them itself (for example across root
 *  changes): both or neither. Without them, BaseDag owns the hops and resets them for
 *  each new root. */
type ControlledHops =
  | { hops: DagHops; onHopsChange: (hops: DagHops) => void }
  | { hops?: undefined; onHopsChange?: undefined };

type BaseDagProps = ControlledHops & {
  rootUniqueId: string;
  /** Shown in the hop bar's path box for the whole-project view, which has no root
   *  node to print. */
  projectName?: string | null;
  /** Rendered on the far left of the hop bar's own holder -- see DagHopBar. */
  topBarLeft?: ReactNode;
  /** Clicking a resource pill in the Groups view bubbles here -- the caller is
   *  expected to make it the new root (BaseDag resets hops to 1+/+1 whenever
   *  rootUniqueId changes, see below). Absent in contexts that don't support
   *  recentering (e.g. the small embedded preview); Groups still renders,
   *  clicking a pill just does nothing. */
  onRecenter?: (uniqueId: string) => void;
  /** Clicking a DAG canvas node bubbles here -- the caller is expected to open
   *  that node's detail drawer. Absent in contexts with no drawer to open
   *  (e.g. the small embedded preview); clicking a node still selects it
   *  (React Flow's own behavior, unchanged), it just doesn't open anything. */
  onNodeClick?: (uniqueId: string) => void;
  /** Double-clicking a canvas node bubbles here instead of zooming in. */
  onNodeDoubleClick?: (uniqueId: string, data: DagNodeData) => void;
  /** The canvas theme, for a host that themes the page itself. Without it, the
   *  canvas follows the app theme (`useTheme`), which also sets the document's theme
   *  class. */
  colorMode?: 'light' | 'dark';
};

// const LINEAGE_DEPTH = 3;

// Default hop depth, both directions -- matches the Figma states' "1+ / +1" default.
const DEFAULT_HOPS = 1;
// Whole-project view: upstream is already "max" (it starts at the top), downstream
// opens on 3 so a large project doesn't render in full until asked.
const PROJECT_DEFAULT_UPSTREAM_HOPS = Infinity;
const PROJECT_DEFAULT_DOWNSTREAM_HOPS = 3;

function defaultHops(rootUniqueId: string) {
  return isProjectLineageRoot(rootUniqueId)
    ? {
        upstream: PROJECT_DEFAULT_UPSTREAM_HOPS,
        downstream: PROJECT_DEFAULT_DOWNSTREAM_HOPS,
      }
    : { upstream: DEFAULT_HOPS, downstream: DEFAULT_HOPS };
}

// Hoisted: an object literal here would be a new prop identity on every render, which
// React Flow treats as a changed edge default.
const DEFAULT_EDGE_OPTIONS = { type: 'smoothstep' };

// Below this zoom, individual node cards read as unreadable clutter -- collapse
// every unselected node to just its resource badge (see DagNode, isCompact).
const DAG_COMPACT_ZOOM_THRESHOLD = 0.25;

// xyflow's own floor -- the absolute farthest anyone can ever zoom out,
// regardless of graph size. `minZoom` itself is computed per-graph below
// (see the fitView effect) and is usually higher than this; this is just
// the fallback for the first frame, before there's a container size to
// compute the real one from, and the ceiling on how permissive a huge
// graph's computed floor is allowed to be.
const ABSOLUTE_MIN_ZOOM = 0.1;
// How far past a tight `fitView` a user can zoom out before hitting the
// floor -- 0.5 means "half again as much empty space as fitting the whole
// graph exactly." Gates zoom-out to the graph's own size instead of xyflow's
// flat ABSOLUTE_MIN_ZOOM, which on a small graph left a sea of dead canvas
// in every direction.
// const FIT_MIN_ZOOM_RATIO = 0.5;

interface BaseDagCanvasProps {
  upstreamHops: number;
  downstreamHops: number;
  onUpstreamChange: (hops: number) => void;
  onDownstreamChange: (hops: number) => void;
  topBarLeft?: ReactNode;
  onRecenter?: (uniqueId: string) => void;
  onNodeClick?: (uniqueId: string) => void;
  onNodeDoubleClick?: (uniqueId: string, data: DagNodeData) => void;
  projectName?: string | null;
  colorMode: 'light' | 'dark';
}

/** The canvas themed by the app theme. A separate component so a host-themed canvas
 *  never calls `useTheme`, whose effect rewrites the document's theme class. */
function AppThemedBaseDagCanvas(props: Omit<BaseDagCanvasProps, 'colorMode'>) {
  // React Flow stamps `light` or `dark` on the canvas root for its own theming, and
  // biga's tokens are scoped by those exact class names (`:root .light` / `:root .dark`
  // in styles/tokens.css). So the canvas is a theme scope whether we want one or not,
  // and leaving it on the default (`light`) re-themes every token inside it — a dark
  // app would render a light node on a dark page. `colorMode="system"` is not an escape
  // hatch either: it resolves to a class from the media query. Feed it the app's
  // resolved theme instead.
  const { resolved } = useTheme();
  return <BaseDagCanvas {...props} colorMode={resolved} />;
}

function BaseDagCanvas({
  upstreamHops,
  downstreamHops,
  onUpstreamChange,
  onDownstreamChange,
  topBarLeft,
  onRecenter,
  onNodeClick,
  onNodeDoubleClick,
  projectName,
  colorMode,
}: BaseDagCanvasProps) {
  const { nodes, edges, onNodesChange, onEdgesChange, onConnect } = useLineageFlow();
  const { status, error, rootUniqueId } = useLineageStatus();
  const [ref, { width, height }] = useMeasure();
  // Positions the cards once React Flow has measured them — see the hook. Must be
  // under the <ReactFlow> below, which is what does the measuring.
  useLayoutWhenMeasured();
  // A boolean rather than the nodes: this component only needs to know whether there
  // is a laid-out graph to frame, and a primitive doesn't change identity on every
  // drag frame.
  const isLaidOut = useLineageStore((s) => s.isLaidOut);
  // Keeps its identity until the set of shown nodes really changes, so this wakes on a
  // filter change but not on a drag.
  const selectedNodeIds = useLineageStore((s) => s.selectedNodeIds);
  const { fitView } = useReactFlow();
  const setCompact = useLineageStore((s) => s.setCompact);
  const [view, setView] = useState<'groups' | 'dag'>('dag');
  // A pill click in Groups always drops back to the DAG view, in addition to
  // whatever the caller does with the new root (BaseDag resets hops itself).
  const onSelectGroupResource = useCallback(
    (uniqueId: string) => {
      setView('dag');
      onRecenter?.(uniqueId);
    },
    [onRecenter],
  );
  const fullscreenTarget = useRef<HTMLDivElement>(null);

  // xyflow's own flat 0.1 until the graph-relative floor below computes its
  // first real value.
  const [minZoom, _setMinZoom] = useState(ABSOLUTE_MIN_ZOOM);

  // Frame the graph once it has been laid out. Keyed on `isLaidOut`, not on `nodes` —
  // the latter changes on every drag and would yank the viewport out from under the
  // cursor. Before the layout there is nothing worth framing: the cards are stacked at
  // the origin waiting to be measured, and fitting on that would frame a single point
  // and then have to jump. A new `selectedNodeIds` re-frames too: the store has laid
  // the graph out again around the nodes it now shows, e.g. after a resource-type
  // filter change hid half of them.
  useEffect(() => {
    if (!isLaidOut) return;
    const frame = requestAnimationFrame(() => fitView({ padding: 0.2, duration: 200 }));
    return () => cancelAnimationFrame(frame);
  }, [isLaidOut, selectedNodeIds, rootUniqueId, fitView]);

  if (status === 'error' && error) {
    return (
      <div className="err">
        Failed to load lineage: <code className="inline">{error.message}</code>
      </div>
    );
  }
  if (status === 'unsupported') {
    return (
      <p className="muted" style={{ fontSize: 13 }}>
        {UNSUPPORTED_SURFACE_MESSAGE}
      </p>
    );
  }
  if (nodes.length === 0) {
    return (
      <p className="muted flex items-center gap-2" style={{ fontSize: 13 }}>
        <Spinner /> Loading lineage…
      </p>
    );
  }

  return (
    <div ref={fullscreenTarget} className="dag-v2-canvas relative h-full w-full">
      {view === 'dag' ? (
        <ReactFlow
          nodes={nodes}
          edges={edges}
          onNodesChange={onNodesChange}
          onEdgesChange={onEdgesChange}
          onConnect={onConnect}
          onNodeClick={(_, node) => onNodeClick?.(node.id)}
          onNodeDoubleClick={
            onNodeDoubleClick &&
            ((_, node) => onNodeDoubleClick(node.id, node.data as DagNodeData))
          }
          // A caller's double-click replaces React Flow's zoom-in.
          zoomOnDoubleClick={!onNodeDoubleClick}
          // Single subscription point for the LOD compact state -- fires on every
          // pan/zoom frame, but setCompact no-ops unless the threshold is actually
          // crossed, so this doesn't re-render anything on most frames.
          onMove={(_, viewport) =>
            setCompact(viewport.zoom < DAG_COMPACT_ZOOM_THRESHOLD)
          }
          connectionMode={ConnectionMode.Loose}
          fitView
          attributionPosition="bottom-left"
          minZoom={minZoom}
          maxZoom={2}
          defaultEdgeOptions={DEFAULT_EDGE_OPTIONS}
          nodeTypes={DAG_NODE_TYPES}
          colorMode={colorMode}
          nodesConnectable={false}
          // Drag to untangle a busy graph. Positions live in view state only, so a
          // re-layout (new root, depth or selector change) puts nodes back.
          nodesDraggable
          elementsSelectable={true}
          ref={ref}
        >
          <Background color="var(--muted-foreground)" gap={20} size={1} />
        </ReactFlow>
      ) : (
        rootUniqueId && (
          <DagGroupsView
            rootUniqueId={rootUniqueId}
            onSelectResource={onSelectGroupResource}
          />
        )
      )}
      {/* inset-x-4, mirroring DagBottomBar -- topBarLeft (the caller's close+
       *  breadcrumb, if any) and the hop cluster now share this one holder, so
       *  there's no separate overlay to collide with. */}
      <div className="absolute inset-x-4 top-4 z-10">
        <DagHopBar
          path={
            isProjectLineageRoot(rootUniqueId)
              ? (projectName ?? '')
              : rootUniqueId
                ? fqnFromUniqueId(rootUniqueId)
                : ''
          }
          upstreamDisabled={isProjectLineageRoot(rootUniqueId)}
          upstreamHops={upstreamHops}
          downstreamHops={downstreamHops}
          onUpstreamChange={onUpstreamChange}
          onDownstreamChange={onDownstreamChange}
          leftContent={topBarLeft}
        />
      </div>
      {/* Both canvas-docked, not children of <ReactFlow> -- sized against the
       *  container so they stay a fixed size regardless of pan/zoom, same trick
       *  xyflow's own <Panel> uses internally. Together these replace xyflow's
       *  default <Controls>/<MiniMap>: DagZoomControl (inside DagBottomBar) covers
       *  zoom, DagMinimapPanel covers the overview thumbnail. */}
      {/* bottom-20: sits just above DagBottomBar (bottom-4 + its own ~56px height +
       *  a gap), so the two don't collide once the minimap is expanded. */}
      {(height ?? 601) > 600 && (width ?? 601) > 600 && (
        <div className="absolute bottom-20 right-4 z-10">
          <DagMinimapPanel view={view} rootUniqueId={rootUniqueId ?? ''} />
        </div>
      )}
      <div className="absolute inset-x-4 bottom-4 z-10">
        <DagBottomBar
          view={view}
          onViewChange={setView}
          groupsDisabled={isProjectLineageRoot(rootUniqueId)}
          onRefresh={() => fitView({ padding: 0.2, duration: 200 })}
          fullscreenTarget={fullscreenTarget}
        />
      </div>
    </div>
  );
}

/** Owns the one fetch: hydrates the app-wide lineage store from DuckDB, then renders
 *  a canvas that — like any other view of the same graph — reads it back out of the
 *  store rather than taking it as props. Also owns the hop-bar's upstream/downstream
 *  state, since both directions ultimately feed the one fetch below. */
export function BaseDag({
  rootUniqueId,
  projectName,
  topBarLeft,
  onRecenter,
  onNodeClick,
  onNodeDoubleClick,
  hops,
  onHopsChange,
  colorMode,
}: BaseDagProps) {
  const [upstreamHops, setUpstreamHops] = useState(defaultHops(rootUniqueId).upstream);
  const [downstreamHops, setDownstreamHops] = useState(
    defaultHops(rootUniqueId).downstream,
  );
  // Recentering (from a Groups pill, or any other future "make this the root"
  // action) always lands on a fresh 1+/+1 -- without this, hops from the
  // previous root would silently carry over, since BaseDag doesn't remount
  // when only its rootUniqueId prop changes.
  //
  // Adjusted during render, not in an effect. An effect runs after the commit, so
  // the new root would first render -- and fetch -- at the *previous* root's hops,
  // then reset and fetch a second time. Setting state during render instead makes
  // React throw this render away and immediately re-run the body with 1+/+1 already
  // in place, before committing anything or running an effect, so the fetch below
  // only ever sees the reset value. This is React's documented pattern for
  // "adjusting state when a prop changes".
  // https://react.dev/reference/react/useState#storing-information-from-previous-renders
  const [hopsRoot, setHopsRoot] = useState(rootUniqueId);
  if (hopsRoot !== rootUniqueId) {
    setHopsRoot(rootUniqueId);
    setUpstreamHops(defaultHops(rootUniqueId).upstream);
    setDownstreamHops(defaultHops(rootUniqueId).downstream);
  }
  const upstream = hops?.upstream ?? upstreamHops;
  const downstream = hops?.downstream ?? downstreamHops;
  useHydrateLineageStore(rootUniqueId, upstream, downstream);
  const canvas = {
    upstreamHops: upstream,
    downstreamHops: downstream,
    onUpstreamChange: (next: number) =>
      hops ? onHopsChange({ ...hops, upstream: next }) : setUpstreamHops(next),
    onDownstreamChange: (next: number) =>
      hops ? onHopsChange({ ...hops, downstream: next }) : setDownstreamHops(next),
    topBarLeft,
    onRecenter,
    onNodeClick,
    onNodeDoubleClick,
    projectName,
  };
  return colorMode ? (
    <BaseDagCanvas {...canvas} colorMode={colorMode} />
  ) : (
    <AppThemedBaseDagCanvas {...canvas} />
  );
}
