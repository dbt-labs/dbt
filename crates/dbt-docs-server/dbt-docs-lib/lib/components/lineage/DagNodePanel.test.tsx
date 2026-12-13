import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';

import { MetadataDataProvider } from '../../context/MetadataDataProvider';
import { type Navigation, NavigationProvider } from '../../context/NavigationProvider';
import {
  createFakeDataSource,
  makeFakeModelAsset,
} from '../../shared/testing/createFakeDataSource';
import { DagNodePanel } from './DagNodePanel';

const MODEL = makeFakeModelAsset({
  columns: [
    {
      name: 'customer_id',
      description: null,
      dataType: 'integer',
      declaredType: null,
      catalogType: null,
      tags: [],
      meta: {},
    },
  ],
});

const NAVIGATION: Navigation = {
  paths: {
    home: () => '/',
    details: (uniqueId) => `/details/${uniqueId}/`,
    lineage: (uniqueId) => `/lineage/${uniqueId}/`,
  },
  navigate: () => {},
  href: (to) => to,
  Link: () => null,
};

function renderPanel(props: Partial<Parameters<typeof DagNodePanel>[0]> = {}) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const source = createFakeDataSource({ fetchAsset: async () => MODEL });
  render(
    <QueryClientProvider client={client}>
      <MetadataDataProvider source={source}>
        <NavigationProvider navigation={NAVIGATION}>
          <DagNodePanel
            uniqueId={MODEL.uniqueId}
            tab={null}
            onTabChange={() => {}}
            onClose={() => {}}
            collapsed={false}
            onToggleCollapse={() => {}}
            {...props}
          />
        </NavigationProvider>
      </MetadataDataProvider>
    </QueryClientProvider>,
  );
}

async function openActions() {
  fireEvent.keyDown(await screen.findByRole('button', { name: 'More actions' }), {
    key: 'Enter',
  });
  return (await screen.findAllByRole('menuitem')).map((item) => item.textContent);
}

describe('DagNodePanel', () => {
  it('offers the catalog page and a copy of its link by default', async () => {
    renderPanel();
    expect(await openActions()).toEqual([
      ' Open in Catalog',
      ' Copy link to clipboard',
    ]);
  });

  it('can open the file in place of copying a link', async () => {
    const onOpenFile = vi.fn();
    renderPanel({ showCopyLink: false, onOpenFile });
    expect(await openActions()).toEqual([' Open in Catalog', ' Open file']);
    fireEvent.click(screen.getByRole('menuitem', { name: 'Open file' }));
    expect(onOpenFile).toHaveBeenCalledWith(MODEL);
  });

  it('shows a column lineage toggle on each column when asked to', async () => {
    const onShowColumnLineage = vi.fn();
    renderPanel({ tab: 'columns', onShowColumnLineage });
    fireEvent.click(await screen.findByTestId('toggle-column-card-customer_id'));
    expect(onShowColumnLineage).toHaveBeenCalledWith(MODEL.uniqueId, 'customer_id');
  });

  it('leaves the column cards without a toggle by default', async () => {
    renderPanel({ tab: 'columns' });
    await screen.findByTestId('customer_id-card');
    expect(screen.queryByTestId('toggle-column-card-customer_id')).toBeNull();
  });
});
