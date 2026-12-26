import { useState } from 'react';
import { Modal } from '../components/Modal';
import type { HistoryMatches, Session } from '../types';

export function PhoneHistory({ sessions, onSelect, onClose }: { sessions: Session[]; onSelect: (session: Session) => void; onClose: () => void }) {
  const terminals = sessions.filter((session) => session.canAttach && session.transport !== 'chat' && !session.stale);
  const hosts = new Map(terminals.map((session) => [session.hostId, session.hostName]));
  const [query, setQuery] = useState('');
  const [host, setHost] = useState('');
  const [searchResult, setSearchResult] = useState<{ response: HistoryMatches; targets: Map<string, string | undefined> } | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const unavailableHost = host !== '' && !hosts.has(host);
  const selected = host ? terminals.filter((session) => session.hostId === host) : terminals;
  const result = searchResult?.response;
  const matches = (result?.matches ?? []).flatMap((match) => {
    const session = selected.find((entry) => entry.key === match.key);
    const targets = searchResult?.targets;
    return session && targets?.has(match.key) && targets.get(match.key) === match.terminalGeneration
      && session.terminalGeneration === match.terminalGeneration ? [{ match, session }] : [];
  });
  async function search() {
    setBusy(true); setError(''); setSearchResult(null);
    const targets = new Map(selected.slice(0, 200).map(({ key, terminalGeneration }) => [key, terminalGeneration]));
    try {
      const response = await window.agentHQ!.searchHistory(query.trim(), [...targets.keys()]);
      setSearchResult({ response, targets });
    }
    catch (cause) { setError(String(cause)); }
    finally { setBusy(false); }
  }
  return <Modal title="Search session history" onClose={onClose} wide>
    <div className="dialog-heading"><h2>Search session history</h2><button aria-label="Close history search" onClick={onClose}>×</button></div>
    {hosts.size > 1 || unavailableHost ? <label>Host<select value={host} disabled={busy} onChange={(event) => { setHost(event.target.value); setSearchResult(null); setError(''); }}>
      <option value="">All hosts</option>
      {unavailableHost ? <option value={host} disabled>Unavailable host ({host})</option> : null}
      {[...hosts].map(([id, name]) => <option key={id} value={id}>{name}</option>)}
    </select></label> : null}
    <form className="phone-history-search" onSubmit={(event) => { event.preventDefault(); void search(); }}>
      <label>Search retained history<input value={query} onChange={(event) => { setQuery(event.target.value); setSearchResult(null); setError(''); }} disabled={busy} minLength={3} maxLength={200} required /></label>
      <button type="submit" disabled={busy || query.trim().length < 3 || !selected.length}>{busy ? 'Searching…' : 'Search'}</button>
    </form>
    {error ? <p role="alert">{error}</p> : null}
    {unavailableHost ? <p role="status">Choose an available host to continue.</p> : result ? <>
      <p role="status">{matches.length} {matches.length === 1 ? 'match' : 'matches'} in {result.searched} {result.searched === 1 ? 'session' : 'sessions'}{result.truncated ? ' · Results limited.' : ''}</p>
      {result.errors.length ? <p>Some terminal histories were unavailable.</p> : null}
      {matches.map(({ match, session }, index) => (
        <button className="phone-history-result" key={`${match.key}/${index}`} onClick={() => onSelect(session)}>
          <strong>{session.title} · {session.hostName} · line {match.line}</strong><pre>{match.excerpt}</pre>
        </button>
      ))}
    </> : <p>Search retained output from up to eight live terminals without taking control.</p>}
  </Modal>;
}
