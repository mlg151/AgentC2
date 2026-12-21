import type { AttentionItem, Session, SessionMetadata, UsageSample } from './types';
export type { UsageSample } from './types';

export interface CollectedUsageSample extends UsageSample {
  hostId: string;
  hostName: string;
  sessionKey: string;
  provider: string;
  model: string;
  project: string;
}
export interface UsageRow {
  hostId: string;
  hostName: string;
  project: string;
  provider: string;
  model: string;
  totalTokens: number | null;
  costUsd: number | null;
  costPartial: boolean;
  tokenPartial: boolean;
  samples: number;
}
export interface UsageFilters {
  hostId?: string;
  project?: string;
  model?: string;
  from?: string;
  to?: string;
}

function metric(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : null;
}
function label(value: unknown, fallback: string, max = 200): string {
  return typeof value === 'string' && value.trim() ? value.trim().slice(0, max) : fallback;
}

/** Flatten only the whitelisted metrics already present on inventory sessions. */
export function collectUsageSamples(sessions: Session[], metadata: Record<string, SessionMetadata>): CollectedUsageSample[] {
  const result: CollectedUsageSample[] = [];
  for (const session of sessions) {
    for (const sample of session.usageSamples || []) {
      const at = typeof sample.at === 'string' ? Date.parse(sample.at) : NaN;
      if (!Number.isFinite(at)) continue;
      const inputTokens = metric(sample.inputTokens);
      const outputTokens = metric(sample.outputTokens);
      const totalTokens = metric(sample.totalTokens) ?? (inputTokens != null && outputTokens != null ? inputTokens + outputTokens : null);
      const costUsd = metric(sample.costUsd);
      if (inputTokens == null && outputTokens == null && totalTokens == null && costUsd == null) continue;
      result.push({
        ...sample,
        at: new Date(at).toISOString(),
        hostId: session.hostId || 'unknown',
        hostName: session.hostName || session.hostId || 'Unknown host',
        sessionKey: session.key,
        provider: label(sample.provider || session.provider, 'unknown'),
        model: label(sample.model, 'unknown'),
        project: label(metadata[session.key]?.project || sample.project || session.cwd, 'Ungrouped', 500),
        inputTokens,
        outputTokens,
        totalTokens,
        costUsd,
      });
    }
  }
  return result.sort((a, b) => Date.parse(a.at) - Date.parse(b.at));
}

function boundary(value: string | undefined, end = false): number | null {
  if (!value) return null;
  const dateOnly = /^\d{4}-\d{2}-\d{2}$/.test(value);
  const parsed = Date.parse(dateOnly ? `${value}T${end ? '23:59:59.999' : '00:00:00.000'}Z` : value);
  return Number.isFinite(parsed) ? parsed : null;
}

export function filterUsageSamples(samples: CollectedUsageSample[], filters: UsageFilters): CollectedUsageSample[] {
  const from = boundary(filters.from);
  const to = boundary(filters.to, true);
  return samples.filter((sample) => {
    const at = Date.parse(sample.at);
    return (filters.hostId === undefined || filters.hostId === 'all' || sample.hostId === filters.hostId)
      && (!filters.project || sample.project === filters.project)
      && (!filters.model || sample.model === filters.model)
      && (from == null || at >= from) && (to == null || at <= to);
  });
}

export function aggregateUsage(samples: CollectedUsageSample[]): UsageRow[] {
  const groups = new Map<string, UsageRow & { tokens: number; cost: number; tokenSamples: number; costSamples: number; partial: boolean }>();
  for (const sample of samples) {
    const key = JSON.stringify([sample.hostId, sample.project, sample.provider, sample.model]);
    const row = groups.get(key) || {
      hostId: sample.hostId, hostName: sample.hostName, project: sample.project,
      provider: sample.provider, model: sample.model, totalTokens: null, costUsd: null,
      costPartial: false, tokenPartial: false, samples: 0, tokens: 0, cost: 0, tokenSamples: 0, costSamples: 0, partial: false,
    };
    row.samples += 1;
    if (sample.partial) row.partial = true;
    if (sample.totalTokens != null) { row.tokens += sample.totalTokens; row.tokenSamples += 1; }
    if (sample.costUsd != null) { row.cost += sample.costUsd; row.costSamples += 1; }
    groups.set(key, row);
  }
  return [...groups.values()].map(({ tokens, cost, tokenSamples, costSamples, partial, ...row }) => ({
    ...row,
    totalTokens: tokenSamples ? tokens : null,
    costUsd: costSamples ? cost : null,
    tokenPartial: partial || (tokenSamples > 0 && tokenSamples < row.samples),
    costPartial: partial || (costSamples > 0 && costSamples < row.samples),
  })).sort((a, b) => (b.costUsd || 0) - (a.costUsd || 0) || a.hostName.localeCompare(b.hostName) || a.project.localeCompare(b.project) || a.model.localeCompare(b.model));
}

export function isRateLimitAttention(item: Pick<AttentionItem, 'signature' | 'detail' | 'rateLimit' | 'confidence'>): boolean {
  const confirmedProcessExit = item.confidence === 'confirmed' && (item.signature?.startsWith('process:') || /^Process exited with code \d+\.?$/i.test(item.detail || ''));
  if (confirmedProcessExit) return Boolean(item.rateLimit) || item.signature === 'api:rate_limit' || item.signature?.startsWith('rate_limit:');
  return Boolean(item.rateLimit) || item.signature === 'api:rate_limit' || item.signature?.startsWith('rate_limit:') || /rate[ _-]?limit|too many requests|\b429\b/i.test(item.detail || '');
}
