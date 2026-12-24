import { PhoneDevUrls } from './PhoneDevUrls';
import { lazy, Suspense, useMemo } from 'react';
import type { Session } from '../types';
import { companionChatApi } from '../chatClient';
import type { CompanionClient } from './client';

const ChatView = lazy(() => import('../components/ChatView').then((module) => ({ default: module.ChatView })));
const validChatSessionId = (id?: string): id is string => typeof id === 'string' && id.length > 0;

export function PhoneChat({ client, session, connected, onResume, onRefresh, capabilities }: { client: CompanionClient; session: Session; connected: boolean; onResume: () => void; onRefresh: () => void; capabilities?: string[] }) {
  const api = useMemo(() => companionChatApi(client), [client]);
  const chatSessionId = validChatSessionId(session.chatSessionId) ? session.chatSessionId : null;
  return <section className="phone-chat-detail" aria-label={`Session ${session.title}`}><div className="phone-section-heading"><div><h1>{session.title}</h1><p className="phone-muted">{session.hostName} · {session.provider}<br />{session.cwd}</p></div>{session.canResume ? <button disabled={!connected || session.stale} onClick={onResume}>Resume</button> : null}</div><div className="phone-chat">{chatSessionId ? <Suspense fallback={<p role="status">Loading chat…</p>}><ChatView key={`${session.hostId}/${chatSessionId}`} api={api} sessionId={chatSessionId} hostId={session.hostId} connected={connected && !session.stale} onRefresh={onRefresh} /></Suspense> : <p role="status">Chat session ID unavailable</p>}</div><PhoneDevUrls client={client} sessionKey={session.key} target={session.key} connected={connected} capabilities={capabilities} /></section>;
}
