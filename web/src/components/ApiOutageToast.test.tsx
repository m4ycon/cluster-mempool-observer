import { act, render, screen } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { ApiOutage } from '../hooks/useApiOutage';
import { ApiOutageToast } from './ApiOutageToast';

const api = vi.hoisted(() => ({ outage: null as ApiOutage | null }));

vi.mock('../hooks/useApiOutage', () => ({
  useApiOutage: () => api.outage,
}));

beforeEach(() => {
  vi.useFakeTimers();
  api.outage = null;
});

afterEach(() => {
  vi.useRealTimers();
});

describe('ApiOutageToast', () => {
  it('renders nothing while the api is serving', () => {
    const { container } = render(<ApiOutageToast />);

    expect(container).toBeEmptyDOMElement();
  });

  it.each([
    ['bootstrapping', 'RESTARTING'],
    ['waiting_for_node', 'NODE UNAVAILABLE'],
    ['offline', 'OFFLINE'],
  ] as const)('names a %s outage as %s', (kind, title) => {
    api.outage = { kind, since: Date.now() };

    render(<ApiOutageToast />);

    expect(screen.getByRole('status')).toHaveTextContent(title);
  });

  it('counts the time since the feed dropped', () => {
    api.outage = { kind: 'bootstrapping', since: Date.now() - 30_000 };

    render(<ApiOutageToast />);
    expect(screen.getByRole('status')).toHaveTextContent('FOR <1 min');

    act(() => vi.advanceTimersByTime(30_000));
    expect(screen.getByRole('status')).toHaveTextContent('FOR 1 min');
  });
});
