import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import { WebLinksAddon } from '@xterm/addon-web-links';
import '@xterm/xterm/css/xterm.css';
import './preview.css';

export const invoke = (command, args) => window.__TAURI_INTERNALS__.invoke(command, args);
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const encoder = new TextEncoder();
const INPUT_CHUNK = 16 * 1024;
const INPUT_LIMIT = 4 * INPUT_CHUNK;
// URL detection retains at most 2048 plain characters plus 4096 characters
// of an incomplete ANSI sequence (6144 UTF-16 code units). An over-limit
// sequence is dropped and detection restarts at the next chunk, failing closed
// rather than joining stale fragments across a reset.
const URL_CARRY_LIMIT = 2048;
const ANSI_PENDING_LIMIT = 4096;
// Same scope the deployed renderer forwards; a remote target is never tunnelled.
const LOOPBACK = /^https?:\/\/(?:localhost|127\.0\.0\.1|\[::1\]):\d{1,5}(?=[/?#]|$)/i;

// Clicking a link in terminal output must go through the managed tunnel, the
// way the deployed pane does; a new webview is denied outright, so opening the
// URL locally would point at the wrong machine's loopback port.
export function tunnelLink(call, name, uri, setStatus, attachment) {
  if (!LOOPBACK.test(uri)) return false;
  call('terminal_dev_url', { name, attachment, url: uri }).then(
    (mapped) => setStatus(`Tunnel ready: ${mapped}`),
    (error) => setStatus(`Tunnel failed: ${error}`),
  );
  return true;
}

// Embedded previews use only the mapping command. The native snapshot owns the
// validated name/attachment pair; terminal_open_dev_url is reserved for the
// explicit external-browser button below.
export function embeddedPreview(call, name, attachment) {
  return (url) => call('terminal_dev_url', { name, attachment, url });
}

export function snapshotPreview(call, frame) {
  if (!frame || frame.status !== 'ready'
    || typeof frame.name !== 'string' || !frame.name
    || typeof frame.attachment !== 'string' || !frame.attachment) return null;
  return embeddedPreview(call, frame.name, frame.attachment);
}

const previewBridges = new Map();
const previewBridge = (sessionKey, url) => {
  const map = previewBridges.get(sessionKey);
  return map ? map(url) : Promise.reject(new Error('The native development preview is not attached'));
};
if (typeof window !== 'undefined') window.agentc2Preview ??= previewBridge;
export function registerPreviewBridge(key, bridge) {
  if (bridge) previewBridges.set(key, bridge);
  else previewBridges.delete(key);
}

// While a startup stage is pending, report whether the event loop is still
// running. A timer that keeps firing means the promise is wedged (a missing
// xterm callback); a timer that stops means the renderer itself stopped.
function heartbeat(stage, setStatus) {
  let beats = 0;
  const timer = setInterval(() => {
    beats += 1;
    setStatus(`Waiting for tmux… ${stage}; event loop alive (${beats} heartbeat${beats === 1 ? '' : 's'})`);
  }, 1000);
  return () => { clearInterval(timer); return beats; };
}

// A stalled IPC promise or xterm parser callback must not leave the view in
// Waiting forever. Do not proceed to input or resize when a startup stage fails.
async function awaitTerminalStartup(promise, deadline, stage) {
  let timer;
  try {
    return await Promise.race([promise, new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`Timed out waiting for tmux (${stage})`)), Math.max(0, deadline - performance.now()));
    })]);
  } finally {
    clearTimeout(timer);
  }
}

async function snapshot(signal, setCanDetach, call = invoke) {
  // A reconnect may need a remote probe and a PTY handshake, each
  // independently bounded by the backend.
  const deadline = performance.now() + (call === invoke ? 10_000 : 35_000);
  do {
    const frame = await awaitTerminalStartup(call('terminal_snapshot'), deadline, 'snapshot response');
    if (signal.aborted) return;
    setCanDetach(frame.detachable === true, frame.detachable === true || frame.status === 'closed');
    if (frame.status === 'closed') throw new Error(`tmux connection closed (client exit ${frame.code})`);
    if (frame.status !== 'waiting') return frame;
    await delay(25);
  } while (!signal.aborted && performance.now() < deadline);
  if (signal.aborted) return;
  throw new Error('Timed out waiting for a terminal snapshot');
}

// Return the end of an ANSI sequence, or null when its final byte has not
// arrived. The caller keeps that suffix out of URL detection until it completes.
function ansiSequenceEnd(input, start) {
  let i = start + 1;
  const first = input.charCodeAt(start);
  let state;
  if (first === 0x1b) {
    if (i >= input.length) return null;
    const next = input.charCodeAt(i++);
    if (next === 0x5b) state = 'csi';
    else if (next === 0x5d) state = 'osc';
    else if (next === 0x50 || next === 0x58 || next === 0x5e || next === 0x5f) state = 'string';
    else if (next === 0x5c) return i;
    else if (next >= 0x20 && next <= 0x2f) state = 'escape';
    else if (next >= 0x30 && next <= 0x7e) return i;
    else return start + 1;
  } else if (first === 0x9b) state = 'csi';
  else if (first === 0x9d) state = 'osc';
  else if (first === 0x90 || first === 0x98 || first === 0x9e || first === 0x9f) state = 'string';
  else return i; // A standalone C1 control or DEL.

  while (i < input.length) {
    const code = input.charCodeAt(i);
    if (state === 'csi') {
      if (code >= 0x40 && code <= 0x7e) return i + 1;
      if (code >= 0x20 && code <= 0x3f) { i += 1; continue; }
      return i; // Leave an invalid/control byte for the outer scanner.
    }
    if (state === 'escape') {
      if (code >= 0x30 && code <= 0x7e) return i + 1;
      if (code >= 0x20 && code <= 0x2f) { i += 1; continue; }
      return i;
    }
    if (state === 'osc' && code === 0x07) return i + 1;
    if (code === 0x9c) return i + 1;
    if (code === 0x1b) {
      if (i + 1 >= input.length) return null;
      if (input.charCodeAt(i + 1) === 0x5c) return i + 2;
    }
    i += 1;
  }
  return null;
}

function ansiText(input) {
  let plain = '';
  let pending = '';
  let i = 0;
  while (i < input.length) {
    const code = input.charCodeAt(i);
    if (code !== 0x1b && code !== 0x7f && (code < 0x80 || code > 0x9f)) {
      plain += input[i++];
      continue;
    }
    const end = ansiSequenceEnd(input, i);
    if (end === null) {
      // Keep the suffix for streaming callers. A complete snapshot also gets
      // this signal so it cannot finalize the partial URL immediately before
      // a truncated sequence; feedUrls drops that snapshot's carry.
      pending = input.slice(i);
      break;
    }
    i = end;
  }
  return { plain, pending };
}

async function openTerminal(container, setStatus, setCanAttach, setCanDetach, signal, issue, call = invoke, onFrame, onUrls) {
  const setSwitchable = (detachable, reconnectable) => { setCanAttach(detachable); setCanDetach(detachable, reconnectable); };
  setStatus('Opening terminal…');
  let frame = await snapshot(signal, setSwitchable, call);
  if (signal.aborted) return;
  let publishedFrame;
  let publishUrls = () => {};
  const publishFrame = () => {
    if (signal.aborted) return;
    if (container.dataset) container.dataset.attachment = frame.attachment || '';
    if (container.dataset) container.dataset.session = frame.name || '';
    if (!onFrame) return;
    const bridge = snapshotPreview(call, frame);
    const identity = bridge ? JSON.stringify([frame.name, frame.attachment]) : '';
    if (identity === publishedFrame) return;
    publishedFrame = identity;
    onFrame(bridge);
  };
  publishFrame();
  if (frame.status === 'disabled') {
    setStatus(issue ?? 'No session selected. List tmux sessions to attach.');
    setCanAttach(true);
    return;
  }

  // Mirror the deployed terminal: a loopback link goes through the managed
  // tunnel so a forwarded port works from the app, and anything else is denied
  // rather than opening a second webview. Detection is left to the addon so the
  // shipped `linkHandler` keeps its click-through behavior.
  const openTunnel = (uri) => tunnelLink(call, frame.name, uri, setStatus, frame.attachment);
  const term = new Terminal({ disableStdin: true, theme: { background: '#101719', foreground: '#e3f1ee' } });
  const fit = new FitAddon();
  term.loadAddon(fit);
  term.loadAddon(new WebLinksAddon((event, uri) => {
    event.preventDefault();
    openTunnel(uri);
  }));
  container.hidden = false;
  term.open(container);
  const tools = document.createElement('div');
  tools.setAttribute('aria-label', 'Development URLs');
  const takeControl = document.createElement('button');
  takeControl.type = 'button';
  takeControl.hidden = true;
  takeControl.textContent = 'Take control of terminal';
  const controls = container.closest('.session-pane')?.querySelector('[data-terminal-controls]')
    ?? container.closest('main')?.querySelector('[data-terminal-controls]');
  if (controls) controls.append(takeControl);
  takeControl.addEventListener('click', async () => {
    takeControl.disabled = true;
    try {
      await call('terminal_take', { attachment: frame.attachment });
    } catch (error) {
      if (!signal.aborted) setStatus(`Could not take control: ${error}`);
    } finally {
      takeControl.disabled = false;
    }
  });
  const detected = new Set();
  let publishedUrls;
  publishUrls = () => {
    const value = JSON.stringify([...detected]);
    if (value === publishedUrls) return;
    publishedUrls = value;
    onUrls?.(value);
  };
  const decoder = new TextDecoder();
  let carry = '';
  function feedUrls(data, completeSnapshot = false) {
    const { name, attachment, autoForward } = frame;
    const input = carry + (typeof data === 'string' ? data : decoder.decode(data, { stream: true }));
    const { plain, pending } = ansiText(input);
    const incompleteAnsi = pending.length > 0;
    if (pending.length > ANSI_PENDING_LIMIT) {
      carry = '';
      return;
    }
    // A complete snapshot has no future chunk to finish its trailing sequence.
    // Drop the whole carry instead of finalizing the URL before that sequence.
    carry = completeSnapshot && incompleteAnsi ? '' : plain.slice(-URL_CARRY_LIMIT) + pending;
    for (const match of plain.matchAll(/https?:\/\/(?:localhost|127\.0\.0\.1|\[::1\]):\d{1,5}(?:[/?#][^\s<>"'`\\\x00-\x1f]*)?(?=[\s<>"'`\\\x00-\x1f),;\]]|$)/gi)) {
      // Streaming output can end in the middle of a URL. Wait for a delimiter,
      // unless this is a complete snapshot with no trailing incomplete ANSI.
      if ((!completeSnapshot || incompleteAnsi) && match.index + match[0].length === plain.length) continue;
      const url = match[0].replace(/[),.;!?]+$/, '');
      if (detected.size >= 8 || detected.has(url)) continue;
      let port;
      try { port = new URL(url).port || (url.toLowerCase().startsWith('https') ? '443' : '80'); } catch { continue; }
      if (port === '0') continue;
      detected.add(url);
      const button = document.createElement('button');
      const field = document.createElement('input');
      field.hidden = true;
      field.readOnly = true;
      field.setAttribute('aria-label', 'Local development URL');
      field.onfocus = () => field.select();
      const openButton = document.createElement('button');
      openButton.type = 'button';
      openButton.textContent = 'Open browser';
      openButton.hidden = true;
      openButton.onclick = async () => {
        if (openButton.disabled) return;
        openButton.disabled = true;
        try {
          const mapped = await call('terminal_open_dev_url', { name, attachment, url });
          if (signal.aborted) return;
          field.value = mapped;
          field.hidden = false;
          setStatus('Development URL opened in your browser.');
        } catch (error) {
          if (!signal.aborted) setStatus(String(error));
        } finally { openButton.disabled = false; }
      };
      button.type = 'button';
      button.textContent = `Tunnel :${port}`;
      button.onclick = async () => {
        if (button.disabled) return;
        button.disabled = true;
        field.hidden = true;
        openButton.hidden = true;
        try {
          field.value = await call('terminal_dev_url', { name, attachment, url });
          if (signal.aborted) return;
          field.hidden = false;
          openButton.hidden = false;
          field.focus();
          button.textContent = `Tunnel :${port}`;
          setStatus('Development URL ready. Open the selected link in your browser.');
        } catch (error) {
          if (!signal.aborted) setStatus(String(error));
          button.textContent = `Retry :${port}`;
        } finally { button.disabled = false; }
      };
      if (!tools.isConnected) container.before(tools);
      tools.append(button, field, openButton);
      if (autoForward === true) {
        void (async () => {
          await button.onclick();
          if (!signal.aborted && !openButton.hidden) await openButton.onclick();
        })().catch(() => {});
      }
    }
    publishUrls();
  }
  const write = data => new Promise(resolve => term.write(data, resolve));
  let acceptingInput = false;
  let inputFailed = false;
  let pendingInput = 0;
  let inputQueue = Promise.resolve();
  let inputEpoch = 0;
  let resizing;
  let requestedSize;
  let fitFrame;
  let fitPending = false;
  let pendingResizeEvent;

  // Opt-in: name why typed bytes were dropped instead of losing them
  // silently. This is purely observational: it must never alter the status the
  // operator relies on, and must never throw into the input path, or a
  // diagnostic could disable stdin after a write that actually succeeded.
  // WebKit console output does not reach the app log the packaged probe reads,
  // so report through the diagnostic command, which writes to stderr. Still
  // purely observational: the call is fire-and-forget and cannot throw into the
  // input path, and the flag is decided by Rust as well as here.
  const diagnostics = frame.diagnostics;
  const noteInput = diagnostics
    ? (reason) => {
        try { void call('terminal_diagnostic', { message: `input ${reason}` }).catch(() => {}); } catch { /* ignore */ }
      }
    : () => {};
  const noteRendererError = ({ error, lineno, colno }) => {
    const name = ['TypeError', 'RangeError', 'ReferenceError', 'SyntaxError', 'DOMException', 'Error'].includes(error?.name)
      ? error.name : 'unknown';
    noteInput(`terminal renderer error ${name} at ${lineno}:${colno}`);
  };
  if (diagnostics) window.addEventListener('error', noteRendererError);

  function stopInput() {
    acceptingInput = false;
    term.options.disableStdin = true;
    inputEpoch++;
    pendingInput = 0;
  }

  // WebKit can deliver text and paste to the previously focused textarea
  // even after Overwatch makes the pane inert. Guard the PTY boundary too.
  const paneInert = () => container.closest?.('.pane-grid')?.inert;

  function input(bytes) {
    if (paneInert()) return;
    if (signal.aborted || !acceptingInput || inputFailed) {
      noteInput(`dropped: aborted=${signal.aborted} accepting=${acceptingInput} failed=${inputFailed} bytes=${bytes.length}`);
      return;
    }
    if (pendingInput + bytes.length > INPUT_LIMIT) {
      inputFailed = true;
      term.options.disableStdin = true;
      setStatus(frame.detachable ? 'Input limit reached. Reconnect to send more input.' : 'Input limit reached. Restart the preview to send more input.');
      return;
    }
    pendingInput += bytes.length;
    const epoch = inputEpoch;
    const { attachment } = frame;
    inputQueue = inputQueue.then(async () => {
      for (let offset = 0; offset < bytes.length && epoch === inputEpoch && acceptingInput && !inputFailed && !signal.aborted; offset += INPUT_CHUNK) {
        try {
          await call('terminal_input', { attachment, bytes: Array.from(bytes.subarray(offset, offset + INPUT_CHUNK)) });
          noteInput(`sent ${bytes.length} bytes`);
        } catch (error) {
          noteInput(`rejected: ${error}`);
          throw error;
        }
      }
    }).catch(error => {
      if (epoch !== inputEpoch || signal.aborted) return;
      inputFailed = true;
      term.options.disableStdin = true;
      setStatus(`Input stopped: ${error}`);
    }).finally(() => { if (epoch === inputEpoch) pendingInput -= bytes.length; });
  }

  function mirrorResize(event) {
    const key = `${event.cols}x${event.rows}`;
    if (requestedSize && key !== requestedSize) {
      // A newer container fit owns the renderer. If the native request is still
      // in flight, retain the event so a failed request can mirror its fallback.
      if (resizing) pendingResizeEvent = event;
      return;
    }
    pendingResizeEvent = undefined;
    term.resize(event.cols, event.rows);
  }

  function resize() {
    if (signal.aborted || !acceptingInput) return;
    if (resizing) {
      fitPending = true;
      return;
    }
    // ResizeObserver wakes us when a hidden container becomes visible. Cell
    // metrics can arrive a frame later without another container size change.
    if (!container.clientWidth || !container.clientHeight) return;
    const size = fit.proposeDimensions();
    if (!Number.isFinite(size?.cols) || !Number.isFinite(size?.rows)) {
      if (fitFrame === undefined) {
        fitFrame = requestAnimationFrame(() => {
          fitFrame = undefined;
          resize();
        });
      }
      return;
    }
    const cols = Math.max(20, Math.min(400, size.cols));
    const rows = Math.max(3, Math.min(150, size.rows));
    const key = `${cols}x${rows}`;
    // Poll events can arrive on either side of the invoke result. xterm's
    // mirror dimensions alone cannot confirm a successful native resize.
    if (key === requestedSize) return;
    // Keep xterm matched to the container while the native resize is in flight;
    // waiting for the tmux event leaves the old screen clipped after a shrink.
    term.resize(cols, rows);
    requestedSize = key;
    pendingResizeEvent = undefined;
    const { attachment } = frame;
    resizing = call('terminal_resize', { attachment, cols, rows }).catch(error => {
      requestedSize = undefined;
      if (pendingResizeEvent) {
        term.resize(pendingResizeEvent.cols, pendingResizeEvent.rows);
        pendingResizeEvent = undefined;
      }
      if (!signal.aborted) setStatus(`Resize failed: ${error}`);
    }).finally(() => {
      resizing = undefined;
      pendingResizeEvent = undefined;
      if (fitPending) {
        fitPending = false;
        resize();
      }
    });
  }

  let uploadingImage = false;
  async function pasteImage(event) {
    if (!event.isTrusted || signal.aborted || !acceptingInput || inputFailed || paneInert()) return;
    const clipboard = event.clipboardData;
    const image = [...(clipboard?.files || [])].find(file => ['image/png', 'image/jpeg'].includes(file.type))
      || [...(clipboard?.items || [])].find(item => ['image/png', 'image/jpeg'].includes(item.type))?.getAsFile();
    if (!image) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    if (uploadingImage) return;
    if (image.size > 8 * 1024 * 1024) { setStatus('Clipboard PNG exceeds 8 MB.'); return; }
    uploadingImage = true;
    const { name, attachment } = frame;
    try {
      let png = image;
      if (image.type === 'image/jpeg') {
        const bitmap = await createImageBitmap(image);
        try {
          if (!bitmap.width || !bitmap.height || bitmap.width > 10_000 || bitmap.height > 10_000 || bitmap.width * bitmap.height > 24_000_000) throw new Error('Clipboard image dimensions are too large');
          const canvas = document.createElement('canvas');
          canvas.width = bitmap.width;
          canvas.height = bitmap.height;
          canvas.getContext('2d').drawImage(bitmap, 0, 0);
          png = await new Promise(resolve => canvas.toBlob(resolve, 'image/png'));
        } finally { bitmap.close(); }
      }
      if (!png || png.size > 8 * 1024 * 1024) throw new Error('Clipboard PNG is invalid or exceeds 8 MB');
      const encoded = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(String(reader.result).split(',')[1]);
        reader.onerror = () => reject(new Error('Could not read clipboard image'));
        reader.readAsDataURL(png);
      });
      await inputQueue;
      if (signal.aborted || !acceptingInput) return;
      if (frame.attachment !== attachment) throw new Error('Terminal attachment changed; no image was uploaded');
      await call('terminal_paste_image', { name, attachment, png: encoded, bracketed: term.modes.bracketedPasteMode });
      if (!signal.aborted) setStatus('Image path inserted. Review it before submitting.');
    } catch (error) { if (!signal.aborted) setStatus(`Image paste stopped: ${error}`); }
    finally { uploadingImage = false; }
  }
  container.addEventListener('paste', pasteImage, true);
  term.onData(data => {
    noteInput(`xterm emitted ${data.length} chars`);
    input(encoder.encode(data));
  });
  term.onBinary(data => input(Uint8Array.from(data, char => char.charCodeAt(0))));
  const observer = new ResizeObserver(() => { void resize(); });
  observer.observe(container);
  try {
    while (!signal.aborted) {
      setStatus('Waiting for tmux…');
      const deadline = performance.now() + 20_000;
      let started = false;
      const startup = (promise, stage) => {
        if (started) return promise;
        if (frame.diagnostics) setStatus(`Waiting for tmux… ${stage}`);
        return awaitTerminalStartup(promise, deadline, stage);
      };
      // Keep a partial startup repaint out of view. xterm still measures
      // its cells and applies the snapshot and first ordered batch.
      if (term.element) term.element.style.visibility = 'hidden';
      term.reset();
      term.resize(frame.cols, frame.rows);
      requestedSize = `${frame.cols}x${frame.rows}`;
      await startup(write(frame.text), 'snapshot write');
      carry = '';
      decoder.decode();
      if (!signal.aborted) feedUrls(frame.text, true);
      let sequence = frame.sequence;
      while (!signal.aborted) {
        const batch = await startup(call('terminal_poll', { attachment: frame.attachment }), 'poll response');
        const readOnly = batch.canControl === false;
        if (readOnly && acceptingInput) {
          stopInput();
          requestedSize = undefined;
        }
        if (frame.diagnostics && !acceptingInput) {
          setStatus(`Waiting for tmux… poll resolved: ${batch.events.length} events, ready=${batch.ready}`);
        }
        let gap = false;
        for (const event of batch.events) {
          if (signal.aborted) break;
          if (event.type === 'resize') {
            if (frame.diagnostics && !acceptingInput) {
              setStatus(`Waiting for tmux… resize event: ${event.cols}×${event.rows}`);
            }
            mirrorResize(event);
            void resize();
          } else {
            if (event.sequence !== sequence + 1) { gap = true; break; }
            sequence = event.sequence;
            const bytes = Uint8Array.from(event.bytes);
            const stage = `output write #${sequence}, ${bytes.length} bytes`;
            // Keep link discovery after xterm consumes the chunk. WKWebView
            // has stalled on the first output write with scanning in this path.
            const stopHeartbeat = frame.diagnostics && !acceptingInput ? heartbeat(stage, setStatus) : () => 0;
            let beats;
            try {
              await startup(write(bytes), stage);
            } finally {
              beats = stopHeartbeat();
            }
            if (!signal.aborted) feedUrls(bytes);
            if (frame.diagnostics && !acceptingInput) {
              setStatus(`Waiting for tmux… xterm callback #${sequence} after ${beats} heartbeat${beats === 1 ? '' : 's'}`);
            }
            if (frame.diagnostics && !acceptingInput) {
              setStatus(`Waiting for tmux… xterm callback #${sequence}`);
            }
          }
        }
        if (signal.aborted || gap) break;
        if (batch.resnapshot) break; // Lost the display subscription, not the PTY.
        if (batch.disconnected) {
          // Invalidate queued chunks before opening a replacement PTY. The
          // native attachment check also fences any outstanding IPC write.
          stopInput();
          inputFailed = false;
          setStatus('Connection lost. Reconnecting terminal…');
          try {
            await call('terminal_reconnect');
          } catch (error) {
            setStatus(`Could not reconnect: ${error}`);
            break;
          }
          // The replacement needs a fresh snapshot and attachment generation.
          break;
        }
        // A full poll batch can report ready=false while output is queued.
        // Only a new snapshot starts a new startup deadline.
        if (!started && batch.ready) {
          started = true;
          if (term.element) {
            term.scrollToBottom();
            term.element.style.visibility = '';
          }
        }
        const canTake = batch.ready && readOnly;
        if (canTake && takeControl.hidden) {
          inputFailed = false;
          setStatus(`Viewing tmux: ${frame.name}`);
        }
        takeControl.hidden = !canTake;
        if (batch.ready && !readOnly && !acceptingInput) {
          acceptingInput = true;
          term.options.disableStdin = inputFailed;
          if (!inputFailed) {
            setStatus(issue ?? `Connected to tmux: ${frame.name}`);
            // The probe reads this from stderr instead of OCR: the runner's
            // tesseract returns noise for captures that plainly show the label,
            // so a non-visual report is the only reliable proof that the native
            // view connected.
            noteInput(`connected ${frame.name} ${frame.sequence}`);
          }
          if (!container.dataset?.pane || container.id === 'terminal') term.focus();
          void resize();
        }
        if (!started && performance.now() >= deadline) throw new Error('Timed out waiting for tmux');
        if (!batch.events.length) await delay(20);
      }
      stopInput();
      await inputQueue;
      if (signal.aborted) break;
      requestedSize = undefined;
      const previous = { name: frame.name, attachment: frame.attachment };
      frame = await snapshot(signal, setSwitchable, call);
      if (signal.aborted) break;
      if (frame.name !== previous.name || frame.attachment !== previous.attachment) {
        detected.clear();
        tools.replaceChildren();
        tools.remove();
        publishUrls();
      }
      publishFrame();
    }
  } finally {
    stopInput();
    observer.disconnect();
    if (diagnostics) window.removeEventListener('error', noteRendererError);
    tools.remove();
    takeControl.remove();
    if (fitFrame !== undefined) cancelAnimationFrame(fitFrame);
    container.removeEventListener('paste', pasteImage, true);
    // Do not let a write or resize for this view reach the next attachment.
    await Promise.all([inputQueue, resizing]);
    term.dispose();
    container.hidden = true;
  }
}

const preview = {};
export async function startTerminal(container, setStatus, setCanAttach, setCanDetach, id, setRows, slot = preview, call = invoke) {
  const previous = slot.active;
  const previewKey = slot.previewKey;
  const publishFrame = bridge => {
    slot.onFrame?.(bridge);
    if (previewKey) registerPreviewBridge(previewKey, bridge);
  };
  const publishUrls = value => slot.onUrls?.(value);
  previous?.controller.abort();
  const controller = new AbortController();
  const run = async () => {
    await previous?.done;
    if (controller.signal.aborted) return;
    delete container.dataset?.attachment;
    publishFrame(null);
    publishUrls('[]');
    let issue;
    if (id === null || id === true) {
      const reconnect = id === true;
      setStatus(reconnect ? 'Reconnecting terminal…' : 'Detaching terminal…');
      try {
        await call(reconnect ? 'terminal_reconnect' : 'terminal_detach');
      } catch (error) {
        issue = `Could not ${reconnect ? 'reconnect' : 'detach'}: ${error}`;
      }
    } else if (id !== undefined) {
      setStatus('Checking tmux session…');
      setCanAttach(false);
      setCanDetach(false, false);
      try {
        // The single-host preview returns rows. The installed fleet has a
        // separate inventory so a selection never replaces the other hosts.
        const rows = await call('terminal_attach', { id });
        if (controller.signal.aborted) return;
        if (rows) setRows(JSON.stringify(rows));
      } catch (error) {
        if (controller.signal.aborted) return;
        // A failed attach must not fall through to the backend's current
        // attachment, which may be a different session under this pane.
        setStatus(`Could not attach: ${error}`);
        setCanAttach(true);
        setCanDetach(false, false);
        return;
      }
    }
    try {
      await openTerminal(container, setStatus, setCanAttach, setCanDetach, controller.signal, issue, call, publishFrame, publishUrls);
    } catch (error) {
      if (!controller.signal.aborted) {
        setCanAttach(true);
        setStatus(issue ?? `Terminal unavailable: ${error}`);
      }
    } finally {
      publishFrame(null);
      publishUrls('[]');
    }
  };
  slot.active = { controller, done: run() };
  await slot.active.done;
}


export async function confirmStop(container, key, call = invoke) {
  if (!container || document.querySelector('.stop-session')) return;
  const { attachment, session } = container.dataset;
  if (!attachment || !session) throw new Error('Attach to a managed session first.');
  const expectedId = await call('terminal_stop', { attachment });
  if (!expectedId || !container.isConnected || container.dataset.attachment !== attachment) {
    throw new Error('The session changed. Refresh to review it again.');
  }
  if (document.querySelector('.stop-session')) return;
  const dialog = document.createElement('dialog');
  dialog.className = 'room-dialog stop-session';
  dialog.setAttribute('aria-label', 'Stop session');
  dialog.innerHTML = '<h2>Stop session?</h2><p></p><form method="dialog"><button value="cancel" autofocus>Cancel</button><button class="danger" value="stop">Stop session</button></form>';
  const host = key?.split('/tmux:')[0] || 'the attached host';
  const title = container.closest('.session-pane')?.querySelector('.pane-title')?.textContent?.trim();
  const target = title && title !== session ? title + ' (' + session + ')' : session;
  dialog.querySelector('p').textContent = 'End ' + target + ' on ' + host + '? Running processes will be terminated. Detach to leave them running. Interrupt only signals the current task.';
  document.body.append(dialog);
  const decision = new Promise(resolve => dialog.onclose = () => {
    dialog.remove();
    resolve(dialog.returnValue === 'stop');
  });
  dialog.showModal();
  dialog.querySelector('[autofocus]').focus();
  if (!await decision) return;
  if (!container.isConnected || container.dataset.attachment !== attachment) throw new Error('Terminal changed. Nothing stopped.');
  await call('terminal_stop', { attachment, expectedId });
}

// A keyed room pane owns one xterm and one native client. A promotion can
// replace both keys together. Drain both previous clients before reattaching.
const releases = new Set();
export function mountRoomTerminal(container, setStatus, setCanAttach, setCanDetach, key, onFrame, onUrls) {
  const pane = container.dataset.pane;
  if (pane !== 'A' && pane !== 'B') throw new Error('Invalid terminal pane');
  const slot = { onFrame, onUrls, previewKey: key };
  let closed = false;
  const call = async (command, args = {}) => {
    const snapshot = command === 'terminal_snapshot';
    // Preview identity already names the attachment; do not add room-only
    // transport fields to the exact mapping payload. The backend resolves A/B
    // from that identity and rejects a stale snapshot.
    const previewCommand = command === 'terminal_dev_url' || command === 'terminal_open_dev_url';
    const result = await invoke(command, previewCommand ? args : { ...args, pane, ...(snapshot ? { expectedKey: key } : {}) });
    if (snapshot && result.name && result.name !== key.split('/tmux:').at(-1)) {
      throw new Error('The terminal does not match this pane');
    }
    return result;
  };
  const launch = async id => {
    setCanAttach(false);
    setCanDetach(false, false);
    await Promise.resolve();
    await Promise.all(releases);
    if (!closed) await startTerminal(container, setStatus, setCanAttach, setCanDetach, id, () => {}, slot, call);
  };
  void launch(key);
  return action => {
    if (closed) return;
    if (action === 'close') {
      closed = true;
      if (!slot.active) return;
      slot.active.controller.abort();
      const release = slot.active.done.catch(() => {}).then(() => call('terminal_detach'))
        .catch(error => console.warn('Could not detach terminal pane', error));
      releases.add(release);
      void release.finally(() => releases.delete(release));
    } else if (action === 'focus') {
      void call('terminal_focus').catch(error => { if (!closed) setStatus(String(error)); });
      container.querySelector('.xterm-helper-textarea')?.focus({ preventScroll: true });
    } else if (action === 'copy') {
      void navigator.clipboard.writeText(key).catch(() => setStatus('Clipboard unavailable'));
    } else if (action === 'stop' || action === 'interrupt') {
      if (slot.busy || !container.dataset.attachment) return;
      slot.busy = true;
      const task = action === 'stop' ? confirmStop(container, key, call)
        : call('terminal_interrupt', { attachment: container.dataset.attachment });
      void task.catch(error => { if (!closed) setStatus(String(error)); }).finally(() => { slot.busy = false; });
    } else if (action === 'attach') void launch(key);
    else if (action === 'detach') void launch(null);
    else if (action === 'reconnect') void launch(true);
  };
}
