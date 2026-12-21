const crypto = require('node:crypto');

// Terminal text is evidence of a possible prompt, never proof of task completion.
function classify(session) {
  if (session.transport === 'chat') return null; // Structured events carry authoritative lifecycle evidence.
  if (session.exitCode !== undefined && session.exitCode !== null) return { kind: Number(session.exitCode) === 0 ? 'completed' : 'failed', confidence: 'confirmed', detail: `Process exited with code ${session.exitCode}.` };
  if (['blocked', 'waiting_for_input', 'requires_action'].includes(session.state)) return { kind: 'input', confidence: 'confirmed', detail: 'The provider reports that this agent needs attention.' };
  const tail = (session.outputTail || '').replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '').split('\n').filter((l) => l.trim()).slice(-8).join('\n');
  if (/(?:\[y\/n\]|\(y\/n\)|allow (?:this|once)|(?:do you want|would you like) to (?:proceed|continue|run|allow)|no, and tell codex|approve (?:this|the)|permission required|waiting for (?:your )?(?:input|approval)|press enter to (?:continue|confirm))/i.test(tail)) return { kind: 'input', confidence: 'inferred', detail: 'Recent terminal output looks like an input or approval prompt. Open the terminal to verify.' };
  return null;
}

// All inbox writers use functional updates so a stale process cannot replace
// notifications persisted by another process. The fallback keeps small test
// doubles with only save() usable.
function appendAttention(items, item) {
  const next = [...items, item];
  if (next.length <= 500) return next;
  const scheduled = next.filter((entry) => entry?.signature?.startsWith('scheduled:'));
  const ordinary = next.filter((entry) => !entry?.signature?.startsWith('scheduled:'));
  const ordinaryLimit = Math.max(0, 500 - scheduled.length);
  return [...scheduled.slice(0, 500), ...(ordinaryLimit ? ordinary.slice(-ordinaryLimit) : [])];
}

function updateAttention(store, mutator) {
  if (typeof store.update === 'function') {
    store.update(mutator);
    return;
  }
  const changes = mutator(store.data);
  if (!changes) return;
  for (const key of Object.keys(changes)) store.save(key, changes[key]);
}

class Attention {
  constructor(store) { this.store = store; this.observed = new Map(); }
  update(sessions) {
    const added = [];
    updateAttention(this.store, (data) => {
      let items = data.attention || [];
      const cursors = { ...(data.attentionCursors || {}) };
      let cursorChanged = false;
      for (const session of sessions) {
        const events = session.events || [];
        const savedCursor = cursors[session.key];
        const cursorId = typeof savedCursor === 'string' ? savedCursor : savedCursor?.id;
        const rememberedAt = typeof savedCursor === 'object' ? Date.parse(savedCursor.at || '') : Math.max(0, ...items.filter((item) => item.sessionKey === session.key && item.signature?.startsWith('hook:')).map((item) => Date.parse(item.createdAt) || 0));
        const cursorAt = Number.isFinite(rememberedAt) ? rememberedAt : 0;
        const cursor = events.findIndex((event) => event.id === cursorId);
        for (const event of events.slice(cursor + 1)) {
          if (!['completed', 'failed', 'input'].includes(event.kind) || typeof event.id !== 'string') continue;
          const eventAt = Date.parse(event.at || '');
          if (Number.isFinite(eventAt) && eventAt < cursorAt - 1000) continue;
          const signature = `hook:${event.id}`;
          if (items.some((i) => i.sessionKey === session.key && i.signature === signature)) continue;
          const item = { id: crypto.randomUUID(), sessionKey: session.key, hostId: session.hostId, title: session.title, provider: session.provider, createdAt: event.at || new Date().toISOString(), acknowledged: Boolean(event.requestId && data.flashResolved?.includes(event.requestId)), requestId: event.requestId || undefined, signature, kind: event.kind, confidence: 'confirmed', detail: event.kind === 'completed' ? `The provider reported that its turn finished. Review the result in ${session.transport === 'chat' ? 'chat' : 'the terminal'}.` : event.kind === 'failed' ? 'The provider reported a failed turn.' : session.transport === 'chat' ? 'The provider needs your input. Open chat to review the exact request.' : event.tool ? `The provider requested permission for ${event.tool}. Review the exact action in Flash Traffic.` : 'The provider reported an input or approval request.' };
          items = appendAttention(items, item); added.push(item);
        }
        if (events.length && cursorId !== events.at(-1).id) {
          const latestAt = Math.max(cursorAt, ...events.map((event) => Date.parse(event.at || '') || 0));
          cursors[session.key] = { id: events.at(-1).id, at: new Date(latestAt || Date.now()).toISOString() };
          cursorChanged = true;
        }
        const signal = classify(session);
        const signature = signal ? `${signal.kind}:${signal.confidence}:${signal.detail}` : '';
        const previous = this.observed.get(session.key);
        this.observed.set(session.key, signature);
        if (!signal || previous === signature) continue;
        if (previous === undefined && items.some((i) => i.sessionKey === session.key && i.signature === signature)) continue;
        const item = { id: crypto.randomUUID(), sessionKey: session.key, hostId: session.hostId, title: session.title, provider: session.provider, createdAt: new Date().toISOString(), acknowledged: false, signature, ...signal };
        items = appendAttention(items, item);
        added.push(item);
      }
      if (!added.length && !cursorChanged) return null;
      return { ...(added.length ? { attention: items } : {}), ...(cursorChanged ? { attentionCursors: cursors } : {}) };
    });
    return added;
  }
  acknowledge(id) {
    updateAttention(this.store, (data) => ({ attention: (data.attention || []).map((i) => id === 'all' || i.id === id ? { ...i, acknowledged: true } : i) }));
    return this.store.data.attention;
  }
  resolveRequests(ids) {
    if (!ids.length) return;
    updateAttention(this.store, (data) => {
      const known = new Set([...(data.flashResolved || []), ...ids]);
      const next = (data.attention || []).map((item) => item.requestId && known.has(item.requestId) && !item.acknowledged ? { ...item, acknowledged: true } : item);
      const changes = {};
      if (known.size !== (data.flashResolved || []).length) changes.flashResolved = [...known].slice(-1000);
      if (next.some((item, index) => item !== (data.attention || [])[index])) changes.attention = next;
      return Object.keys(changes).length ? changes : null;
    });
  }
}
module.exports = { Attention, classify, updateAttention, appendAttention };
