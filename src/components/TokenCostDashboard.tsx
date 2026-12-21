import { useMemo, useState } from 'react';
import type { Session, SessionMetadata } from '../types';
import { aggregateUsage, collectUsageSamples, filterUsageSamples } from '../tokenCost';
import { Modal } from './Modal';

function options(values: string[]) {
  return [...new Set(values)].sort((a, b) => a.localeCompare(b));
}
function money(value: number | null) {
  return value == null ? 'unknown' : `$${value.toFixed(4)}`;
}

export function TokenCostDashboard({ sessions, metadata, rateLimitCount = 0, onReviewRateLimits, onClose }: {
  sessions: Session[];
  metadata: Record<string, SessionMetadata>;
  rateLimitCount?: number;
  onReviewRateLimits?: () => void;
  onClose: () => void;
}) {
  const [hostId, setHostId] = useState('all');
  const [project, setProject] = useState('');
  const [model, setModel] = useState('');
  const [from, setFrom] = useState('');
  const [to, setTo] = useState('');
  const [exactRange, setExactRange] = useState<{ from: string; to: string } | null>(null);
  const samples = useMemo(() => collectUsageSamples(sessions, metadata), [sessions, metadata]);
  const filtered = useMemo(() => filterUsageSamples(samples, { hostId, project, model, from: exactRange?.from ?? from, to: exactRange?.to ?? to }), [samples, hostId, project, model, from, to, exactRange]);
  const rows = useMemo(() => aggregateUsage(filtered), [filtered]);
  const hosts = useMemo(() => options(samples.map((sample) => sample.hostId)), [samples]);
  const projects = useMemo(() => options(samples.map((sample) => sample.project)), [samples]);
  const models = useMemo(() => options(samples.map((sample) => sample.model)), [samples]);
  const tokenSamples = filtered.filter((sample) => sample.totalTokens != null);
  const costSamples = filtered.filter((sample) => sample.costUsd != null);
  const tokens = tokenSamples.reduce((sum, sample) => sum + (sample.totalTokens || 0), 0);
  const cost = costSamples.reduce((sum, sample) => sum + (sample.costUsd || 0), 0);
  const partial = filtered.some((sample) => sample.partial);
  const tokenPartial = partial || (tokenSamples.length > 0 && tokenSamples.length < filtered.length);
  const costPartial = partial || (costSamples.length > 0 && costSamples.length < filtered.length);
  function preset(days?: number) {
    if (!days) { setFrom(''); setTo(''); setExactRange(null); return; }
    const end = new Date();
    const start = new Date(end.getTime() - days * 86400000);
    setFrom(start.toISOString().slice(0, 10));
    setTo(end.toISOString().slice(0, 10));
    setExactRange({ from: start.toISOString(), to: end.toISOString() });
  }
  return <Modal title="Token cost telemetry" onClose={onClose} wide>
    <div className="token-cost-heading">
      <div><h2>Token cost telemetry</h2><p>Read-only usage samples from provider logs and existing chat inventory. No provider requests or new usage storage.</p></div>
      <button type="button" className="icon-button" aria-label="Close token cost telemetry" onClick={onClose}>×</button>
    </div>
    {rateLimitCount > 0 ? <div className="rate-limit-banner" role="alert"><strong>Rate limit alert · {rateLimitCount}</strong><span>Review the affected session before starting another account or preset.</span>{onReviewRateLimits ? <button type="button" className="button-secondary" onClick={onReviewRateLimits}>Review inbox</button> : null}</div> : null}
    <div className="token-cost-summary" aria-label="Usage summary">
      <div><span>Tokens in range</span><strong>{tokenSamples.length ? tokens.toLocaleString() : 'unknown'}</strong>{tokenPartial ? <small>partial{partial ? ' · retained history' : ` · ${filtered.length - tokenSamples.length} samples without tokens`}</small> : null}</div>
      <div><span>Known cost</span><strong>{costSamples.length ? money(cost) : 'unknown'}</strong>{costPartial ? <small>partial{partial ? ' · retained history' : ` · ${filtered.length - costSamples.length} samples without cost`}</small> : null}</div>
      <div><span>Samples</span><strong>{filtered.length}</strong><small>{rows.length} host / project / model groups</small></div>
    </div>
    <div className="token-cost-filters">
      <label>Host<select aria-label="Telemetry host" value={hostId} onChange={(event) => setHostId(event.target.value)}><option value="all">All hosts</option>{hosts.map((host) => <option key={host} value={host}>{samples.find((sample) => sample.hostId === host)?.hostName || host}</option>)}</select></label>
      <label>Project<select aria-label="Telemetry project" value={project} onChange={(event) => setProject(event.target.value)}><option value="">All projects</option>{projects.map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>Model<select aria-label="Telemetry model" value={model} onChange={(event) => setModel(event.target.value)}><option value="">All models</option>{models.map((value) => <option key={value} value={value}>{value}</option>)}</select></label>
      <label>From<input aria-label="Usage from" type="date" value={from} onChange={(event) => { setFrom(event.target.value); setExactRange(null); }} /></label>
      <label>To<input aria-label="Usage to" type="date" value={to} onChange={(event) => { setTo(event.target.value); setExactRange(null); }} /></label>
    </div>
    <div className="token-cost-range-buttons" aria-label="Time range presets"><button type="button" onClick={() => preset(1)}>24 hours</button><button type="button" onClick={() => preset(7)}>7 days</button><button type="button" onClick={() => preset(30)}>30 days</button><button type="button" onClick={() => preset()}>All time</button></div>
    <div className="token-cost-table-wrap">
      {rows.length ? <table className="token-cost-table"><thead><tr><th>Host</th><th>Project</th><th>Provider / model</th><th>Tokens</th><th>Est. cost USD</th><th>Samples</th></tr></thead><tbody>{rows.map((row) => <tr key={JSON.stringify([row.hostId, row.project, row.provider, row.model])}><td>{row.hostName}</td><td>{row.project}</td><td><strong>{row.provider}</strong><small>{row.model}</small></td><td>{row.totalTokens == null ? <>unknown{row.tokenPartial ? <small>partial</small> : null}</> : <>{row.totalTokens.toLocaleString()}{row.tokenPartial ? <small>known · partial</small> : null}</>}</td><td>{money(row.costUsd)}{row.costPartial ? <small>{row.costUsd != null ? 'known · partial' : 'partial'}</small> : null}</td><td>{row.samples}</td></tr>)}</tbody></table> : <div className="token-cost-empty"><h3>No usage samples in this range</h3><p>Provider logs only contribute token or cost fields they explicitly report. Unknown cost is never treated as zero.</p></div>}
    </div>
    <p className="field-note">Costs are provider-reported estimates, not a new price calculation. All time covers retained samples; truncated or uncertain intervals are marked partial. Manual date filters use whole UTC days; rolling presets use exact UTC durations. Header values are reduced to rate-limit metadata; credentials and transcript contents are never included.</p>
  </Modal>;
}
