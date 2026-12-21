import { useEffect, useMemo, useState } from 'react';
import type { HostConfig, OnboardingDiscovery, OnboardingReport, Settings } from '../types';
import { Modal } from './Modal';

const MAX_ONBOARDING_HOSTS = 30;

function statusLabel(status: string): string {
  return ({ ok: 'ready', present: 'found', missing: 'not found', unsupported: 'needs Python 3.10+', error: 'check failed', unknown: 'not checked' } as Record<string, string>)[status] || status;
}

export function FirstRunWizard({ settings, onSave, onComplete, onClose }: { settings: Settings; onSave: (value: Settings) => Promise<void>; onComplete: () => Promise<void>; onClose: () => void }) {
  const [discovery, setDiscovery] = useState<OnboardingDiscovery | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [reports, setReports] = useState<OnboardingReport[]>([]);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState('');
  const candidates = useMemo(() => discovery ? [discovery.local, ...discovery.hosts.slice(0, MAX_ONBOARDING_HOSTS - 1)] : [], [discovery]);

  async function check(hosts: HostConfig[]) {
    setBusy(true); setError('');
    try { setReports(await window.agentHQ!.verifyOnboarding!(hosts)); }
    catch (cause) { setError(String(cause)); }
    finally { setBusy(false); }
  }

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const next = await window.agentHQ!.discoverOnboarding!();
        if (!active) return;
        const hosts = next.hosts.slice(0, MAX_ONBOARDING_HOSTS - 1);
        setDiscovery(next);
        setSelected(new Set(hosts.length ? hosts.map((host) => host.id) : [next.local.id]));
        const checked = await window.agentHQ!.verifyOnboarding!([next.local, ...hosts]);
        if (active) setReports(checked);
      } catch (cause) { if (active) setError(String(cause)); }
      finally { if (active) setBusy(false); }
    })();
    return () => { active = false; };
  }, []);

  async function finish() {
    const chosen = candidates.filter((host) => selected.has(host.id));
    if (!chosen.length) { setError('Select at least one host, or skip setup for now.'); return; }
    const retained = settings.hosts.filter((host) => host.target !== 'your-ssh-host' && host.kind !== 'local');
    const hosts = [...retained, ...chosen].filter((host, index, all) => all.findIndex((other) => other.id === host.id) === index);
    if (hosts.length > MAX_ONBOARDING_HOSTS) { setError('Configure at most 30 hosts. Remove existing hosts in Settings or select fewer here.'); return; }
    if (!hosts.some((host) => host.enabled)) { setError('Enable at least one host.'); return; }
    setBusy(true); setError('');
    try { await onSave({ ...settings, hosts }); onClose(); }
    catch (cause) { setError(String(cause)); setBusy(false); }
  }

  async function skip() {
    setBusy(true); setError('');
    try { await onComplete(); onClose(); }
    catch (cause) { setError(String(cause)); setBusy(false); }
  }

  return <Modal title="First-run setup" onClose={busy ? () => {} : onClose} wide>
    <div className="dialog-heading"><div><h2>Welcome to AgentC2</h2><p>Choose the hosts you want to manage. Existing SSH configuration is only read.</p></div><button aria-label="Close first-run setup" onClick={onClose} className="icon-button" disabled={busy}>×</button></div>
    <p className="field-note">AgentC2 discovers exact host aliases from <code>~/.ssh/config</code>, then checks tmux, Python 3.10+, and the provider executables on each host. It does not change SSH configuration, authenticate providers, or start sessions.</p>
    {error ? <p role="alert" className="form-error">{error}</p> : null}
    {!discovery && busy ? <p role="status">Discovering SSH hosts and checking prerequisites…</p> : null}
    {discovery ? <div className="onboarding-hosts">
      {candidates.map((host) => {
        const report = reports.find((item) => item.host.id === host.id);
        return <fieldset className="host-editor" key={host.id}><legend><label className="checkbox-label"><input type="checkbox" aria-label={`Use ${host.name}`} checked={selected.has(host.id)} disabled={busy} onChange={() => setSelected((current) => { const next = new Set(current); if (next.has(host.id)) next.delete(host.id); else next.add(host.id); return next; })} />{host.name}</label></legend>
          <p className="field-note">{host.kind === 'local' ? 'This computer (WSL on Windows)' : `${host.target} · SSH port ${host.port}`}</p>
          {report ? <div className="onboarding-checks" role="status">
            {report.error ? <p role="alert" className="form-error">{report.error}</p> : <><span>tmux: {statusLabel(report.tmux.status)}{report.tmux.detail ? ` · ${report.tmux.detail}` : ''}</span><span>Python: {report.python.version || statusLabel(report.python.status)} · {statusLabel(report.python.status)}</span><span>Provider CLIs: {report.providers.map((provider) => `${provider.id} ${statusLabel(provider.status)}`).join(' · ')}</span></>}
          </div> : <p className="field-note">Waiting for prerequisite checks…</p>}
        </fieldset>;
      })}
    </div> : null}
    {discovery?.omitted ? <p className="field-note">Only the first {MAX_ONBOARDING_HOSTS - 1} SSH aliases are shown ({discovery.omitted} more not checked). Add hosts later in Settings.</p> : null}
    <p className="field-note">Provider checks report executable availability only; provider authentication remains on the execution host.</p>
    <div className="dialog-actions"><button className="button-secondary" disabled={busy} onClick={() => void skip()}>Skip for now</button><button className="button-secondary" disabled={busy || !candidates.length} onClick={() => void check(candidates)}>Check again</button><button className="button-primary" disabled={busy || !candidates.length} onClick={() => void finish()}>{busy ? 'Checking…' : 'Finish setup'}</button></div>
  </Modal>;
}
