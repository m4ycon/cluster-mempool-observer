import clsx from 'clsx';
import { useEffect, useState } from 'react';
import {
  type ApiOutage,
  type ApiOutageKind,
  useApiOutage,
} from '../hooks/useApiOutage';
import dayjs from '../lib/dayjs';

interface OutageDisplay {
  title: string;
  body: string;
  color: 'bg-orange' | 'bg-warn' | 'bg-alert';
}

const OUTAGE_DISPLAY: Record<ApiOutageKind, OutageDisplay> = {
  bootstrapping: {
    title: 'RESTARTING',
    body: 'The server restarted and is catching up with the node. Data returns when it finishes.',
    color: 'bg-orange',
  },
  waiting_for_node: {
    title: 'NODE UNAVAILABLE',
    body: 'The API is up, but the Bitcoin node is unreachable or still loading.',
    color: 'bg-warn',
  },
  offline: {
    title: 'OFFLINE',
    body: 'The server is not responding.',
    color: 'bg-alert',
  },
};

export function ApiOutageToast() {
  const outage = useApiOutage();
  if (!outage) return null;
  return <OutageNotice outage={outage} />;
}

function OutageNotice({ outage }: { outage: ApiOutage }) {
  const [now, setNow] = useState(Date.now);

  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(id);
  }, []);

  const display = OUTAGE_DISPLAY[outage.kind];

  return (
    <div
      role="status"
      className="fixed right-4 bottom-4 z-50 w-80 max-w-[calc(100vw-2rem)] border border-line bg-bg px-4 py-3 font-mono"
    >
      <div className="flex items-center justify-between gap-2">
        <span className="flex items-center gap-2 text-xs text-ink tracking-widest">
          <span
            aria-hidden="true"
            className={clsx('size-2 rounded-full', display.color)}
          />
          {display.title}
        </span>
        {/* Changes every minute; inside the live region the whole toast would be re-announced each time. */}
        <span aria-hidden="true" className="text-xs text-dim">
          FOR {dayjs(outage.since).from(now, true)}
        </span>
      </div>
      <p className="mt-2 text-xs text-body">{display.body}</p>
    </div>
  );
}
