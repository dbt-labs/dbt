import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { render, waitFor } from '@testing-library/react';
import { ReactFlowProvider } from '@xyflow/react';
import { afterEach, describe, expect, it, vi } from 'vitest';

import { MetadataDataProvider } from '../../context/MetadataDataProvider';
import { createFakeDataSource } from '../../shared/testing/createFakeDataSource';
import { useLineageStore } from '../../stores/lineageStore';
import { BaseDag, type DagHops } from './BaseDag';

function renderDag({
  colorMode,
  hops,
}: { colorMode?: 'light' | 'dark'; hops?: DagHops } = {}) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const fetchLineage = vi.fn(async () => ({ nodes: [], edges: [] }));
  const source = createFakeDataSource({ fetchLineage });
  render(
    <QueryClientProvider client={client}>
      <MetadataDataProvider source={source}>
        <ReactFlowProvider>
          {hops ? (
            <BaseDag
              rootUniqueId="model.jaffle.orders"
              colorMode={colorMode}
              hops={hops}
              onHopsChange={() => {}}
            />
          ) : (
            <BaseDag rootUniqueId="model.jaffle.orders" colorMode={colorMode} />
          )}
        </ReactFlowProvider>
      </MetadataDataProvider>
    </QueryClientProvider>,
  );
  return { fetchLineage };
}

afterEach(() => {
  document.documentElement.className = '';
  useLineageStore.getState().reset();
});

describe('BaseDag', () => {
  it("sets the document's theme class when it follows the app theme", async () => {
    renderDag();
    await waitFor(() =>
      expect(document.documentElement.classList.length).toBeGreaterThan(0),
    );
  });

  it("leaves the document's theme class alone with a host color mode", async () => {
    const { fetchLineage } = renderDag({ colorMode: 'light' });
    await waitFor(() => expect(fetchLineage).toHaveBeenCalled());
    expect(document.documentElement.className).toBe('');
  });

  it("fetches to the deeper of the caller's hop depths", async () => {
    const { fetchLineage } = renderDag({
      colorMode: 'light',
      hops: { upstream: 1, downstream: 4 },
    });
    await waitFor(() =>
      expect(fetchLineage).toHaveBeenCalledWith(expect.objectContaining({ depth: 4 })),
    );
  });
});
