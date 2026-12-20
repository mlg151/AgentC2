import { useCallback, useEffect, useState } from 'react';
import { Modal } from '../components/Modal';
import { OpOrdersSettings } from '../components/OpOrdersSettings';
import type { OpOrder, Settings } from '../types';
import type { CompanionClient } from './client';

export function PhoneOpOrders({ client, settings, onClose }: {
  client: CompanionClient;
  settings: Settings;
  onClose: () => void;
}) {
  const [orders, setOrders] = useState<OpOrder[] | null>(null);
  const [error, setError] = useState('');
  useEffect(() => {
    let active = true;
    void client.request<OpOrder[]>('oporder:list').then((result) => {
      if (active) setOrders(result);
    }).catch((cause) => {
      if (active) setError(String(cause));
    });
    return () => { active = false; };
  }, [client]);

  const close = useCallback(() => {
    // Approval also expires on the desktop if the phone loses its connection.
    void client.request('oporder:cancel').catch(() => {});
    onClose();
  }, [client, onClose]);

  return <Modal title="OpOrders" onClose={close} wide>
    <div className="dialog-heading"><h2>OpOrders</h2><button className="icon-button" aria-label="Close OpOrders" onClick={close}>×</button></div>
    <div className="settings-body">
      {orders ? <OpOrdersSettings
        settings={{ ...settings, opOrders: orders }}
        onSave={async (updated) => {
          const next = updated.opOrders ?? [];
          const previous = orders.find((order) => !next.some((item) => item.id === order.id && item.enabled === order.enabled));
          if (previous) await client.request('oporder:save', previous, !next.some((item) => item.id === previous.id));
        }}
        onApplied={(updated) => setOrders(updated.opOrders ?? [])}
      /> : error ? <p role="alert" className="form-error">{error}</p> : <p role="status">Loading OpOrders…</p>}
    </div>
  </Modal>;
}
