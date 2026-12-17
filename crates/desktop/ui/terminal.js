import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import '@xterm/xterm/css/xterm.css';
import './preview.css';

export const invoke = (command, args) => window.__TAURI_INTERNALS__.invoke(command, args);
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
const encoder = new TextEncoder();
const INPUT_CHUNK = 16 * 1024;
const INPUT_LIMIT = 4 * INPUT_CHUNK;

// Observe xterm's deferred parser without racing or replacing its callback.
function observeFirstWrite(setStatus, pending) {
  let painted = false;
  let heartbeat = '';
  let error = '';
  const report = event => {
    const name = event.error?.name;
    const type = ['TypeError', 'RangeError', 'ReferenceError', 'SyntaxError', 'DOMException', 'Error'].includes(name) ? name : 'other';
    const line = Number.isInteger(event.lineno) ? event.lineno : 0;
    const column = Number.isInteger(event.colno) ? event.colno : 0;
    error = `; page error ${type} @ ${line}:${column}`;
    setStatus(pending + heartbeat + error);
  };
  window.addEventListener('error', report, { once: true });
  const frame = window.requestAnimationFrame(() => { painted = true; });
  const timer = setTimeout(() => {
    heartbeat = `; timer alive, frame=${painted}`;
    setStatus(pending + heartbeat + error);
  }, 1000);
  return () => {
    clearTimeout(timer);
    window.cancelAnimationFrame(frame);
    window.removeEventListener('error', report);
  };
}

async function snapshot(signal, setCanDetach) {
  const deadline = performance.now() + 10_000;
  do {
    const frame = await invoke('terminal_snapshot');
    if (signal.aborted) return;
    setCanDetach(frame.detachable === true, frame.detachable === true || frame.status === 'closed');
    if (frame.status === 'closed') throw new Error(`tmux connection closed (client exit ${frame.code})`);
    if (frame.status !== 'waiting') return frame;
    await delay(25);
  } while (!signal.aborted && performance.now() < deadline);
  if (signal.aborted) return;
  throw new Error('Timed out waiting for a terminal snapshot');
}

async function openTerminal(container, setStatus, setCanAttach, setCanDetach, signal, issue) {
  const setSwitchable = (detachable, reconnectable) => { setCanAttach(detachable); setCanDetach(detachable, reconnectable); };
  setStatus('Opening terminal…');
  let frame = await snapshot(signal, setSwitchable);
  if (signal.aborted) return;
  if (frame.status === 'disabled') {
    setStatus(issue ?? 'No session selected. List tmux sessions to attach.');
    setCanAttach(true);
    return;
  }

  const term = new Terminal({ disableStdin: true, theme: { background: '#101719', foreground: '#e3f1ee' } });
  const fit = new FitAddon();
  term.loadAddon(fit);
  container.hidden = false;
  term.open(container);
  const tools = document.createElement('div');
  tools.setAttribute('aria-label', 'Development URLs');
  container.before(tools);
  const detected = new Set();
  const decoder = new TextDecoder();
  let carry = '';
  function feedUrls(data) {
    const plain = (carry + (typeof data === 'string' ? data : decoder.decode(data, { stream: true }))).slice(-4096).replace(/\x1b\[[0-?]*[ -/]*[@-~]/g, '');
    carry = plain.slice(-2048);
    for (const match of plain.matchAll(/https?:\/\/(?:localhost|127\.0\.0\.1|\[::1\]):\d{1,5}(?:[/?#][^\s<>"'`\\\x00-\x1f]*)?(?=[\s<>"'`\\\x00-\x1f),;\]])/gi)) {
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
      button.type = 'button';
      button.textContent = `Tunnel :${port}`;
      button.onclick = async () => {
        button.disabled = true;
        field.hidden = true;
        try {
          field.value = await invoke('terminal_dev_url', { name: frame.name, url });
          if (signal.aborted) return;
          field.hidden = false;
          field.focus();
          button.textContent = `Tunnel :${port}`;
          setStatus('Development URL ready. Open the selected link in your browser.');
        } catch (error) {
          if (!signal.aborted) setStatus(String(error));
          button.textContent = `Retry :${port}`;
        } finally { button.disabled = false; }
      };
      tools.append(button, field);
    }
  }
  const write = data => {
    feedUrls(data);
    return new Promise(resolve => term.write(data, resolve));
  };
  let acceptingInput = false;
  let inputFailed = false;
  let pendingInput = 0;
  let inputQueue = Promise.resolve();
  let resizing;
  let requestedSize;

  function input(bytes) {
    if (signal.aborted || !acceptingInput || inputFailed) return;
    if (pendingInput + bytes.length > INPUT_LIMIT) {
      inputFailed = true;
      term.options.disableStdin = true;
      setStatus(frame.detachable ? 'Input limit reached. Reconnect to send more input.' : 'Input limit reached. Restart the preview to send more input.');
      return;
    }
    pendingInput += bytes.length;
    inputQueue = inputQueue.then(async () => {
      for (let offset = 0; offset < bytes.length && acceptingInput && !inputFailed && !signal.aborted; offset += INPUT_CHUNK) {
        await invoke('terminal_input', { bytes: Array.from(bytes.subarray(offset, offset + INPUT_CHUNK)) });
      }
    }).catch(error => {
      inputFailed = true;
      term.options.disableStdin = true;
      setStatus(`Input stopped: ${error}`);
    }).finally(() => { pendingInput -= bytes.length; });
  }

  function resize() {
    if (signal.aborted || !acceptingInput || resizing) return;
    const size = fit.proposeDimensions();
    if (!size) return;
    const cols = Math.max(20, Math.min(400, size.cols));
    const rows = Math.max(3, Math.min(150, size.rows));
    const key = `${cols}x${rows}`;
    if (key === requestedSize || (term.cols === cols && term.rows === rows)) return;
    requestedSize = key;
    resizing = invoke('terminal_resize', { cols, rows }).catch(error => {
      if (!signal.aborted) setStatus(`Resize failed: ${error}`);
    }).finally(() => {
      resizing = undefined;
      resize();
    });
  }

  let uploadingImage = false;
  async function pasteImage(event) {
    if (!event.isTrusted || signal.aborted || !acceptingInput || inputFailed) return;
    const clipboard = event.clipboardData;
    const image = [...(clipboard?.files || [])].find(file => ['image/png', 'image/jpeg'].includes(file.type))
      || [...(clipboard?.items || [])].find(item => ['image/png', 'image/jpeg'].includes(item.type))?.getAsFile();
    if (!image) return;
    event.preventDefault();
    event.stopImmediatePropagation();
    if (uploadingImage) return;
    if (image.size > 8 * 1024 * 1024) { setStatus('Clipboard PNG exceeds 8 MB.'); return; }
    uploadingImage = true;
    const name = frame.name;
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
      await invoke('terminal_paste_image', { name, png: encoded, bracketed: term.modes.bracketedPasteMode });
      if (!signal.aborted) setStatus('Image path inserted. Review it before submitting.');
    } catch (error) { if (!signal.aborted) setStatus(`Image paste stopped: ${error}`); }
    finally { uploadingImage = false; }
  }
  container.addEventListener('paste', pasteImage, true);
  term.onData(data => input(encoder.encode(data)));
  term.onBinary(data => input(Uint8Array.from(data, char => char.charCodeAt(0))));
  const observer = new ResizeObserver(() => { void resize(); });
  observer.observe(container);
  try {
    while (!signal.aborted) {
      setStatus('Waiting for tmux…');
      term.reset();
      term.resize(frame.cols, frame.rows);
      if (frame.diagnostics) setStatus('Waiting for tmux… snapshot write pending');
      await write(frame.text);
      let sequence = frame.sequence;
      const deadline = performance.now() + 20_000;
      while (!signal.aborted) {
        if (frame.diagnostics && !acceptingInput) setStatus('Waiting for tmux… poll response pending');
        const batch = await invoke('terminal_poll');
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
            term.resize(event.cols, event.rows);
            void resize();
          } else {
            if (event.sequence !== sequence + 1) { gap = true; break; }
            sequence = event.sequence;
            let stopObserving;
            if (frame.diagnostics && !acceptingInput) {
              const pending = `Waiting for tmux… output write #${sequence} pending, ${event.bytes.length} bytes`;
              setStatus(pending);
              if (sequence === frame.sequence + 1) stopObserving = observeFirstWrite(setStatus, pending);
            }
            try {
              await write(Uint8Array.from(event.bytes));
            } finally {
              stopObserving?.();
            }
            if (frame.diagnostics && !acceptingInput) {
              setStatus(`Waiting for tmux… xterm callback #${sequence}`);
            }
          }
        }
        if (signal.aborted || gap) break;
        if (batch.disconnected) {
          // The deployed client reconnects on its own: drop anything still
          // in flight (never replayed) and re-attach once per outage.
          pendingInput = 0;
          inputQueue = Promise.resolve();
          setStatus('Connection lost. Reconnecting terminal…');
          try {
            await invoke('terminal_reconnect');
          } catch (error) {
            setStatus(`Could not reconnect: ${error}`);
            break;
          }
          continue;
        }
        if (batch.ready && !acceptingInput) {
          acceptingInput = true;
          term.options.disableStdin = inputFailed;
          if (!inputFailed) setStatus(issue ?? `Connected to tmux: ${frame.name}`);
          term.focus();
          void resize();
        }
        if (!acceptingInput && performance.now() >= deadline) throw new Error('Timed out waiting for tmux');
        if (!batch.events.length) await delay(20);
      }
      acceptingInput = false;
      term.options.disableStdin = true;
      await inputQueue;
      if (signal.aborted) break;
      requestedSize = undefined;
      frame = await snapshot(signal, setSwitchable);
    }
  } finally {
    acceptingInput = false;
    term.options.disableStdin = true;
    observer.disconnect();
    tools.remove();
    container.removeEventListener('paste', pasteImage, true);
    // Do not let a write or resize for this view reach the next attachment.
    await Promise.all([inputQueue, resizing]);
    term.dispose();
    container.hidden = true;
  }
}

let active;
export async function startTerminal(container, setStatus, setCanAttach, setCanDetach, id, setRows) {
  const previous = active;
  previous?.controller.abort();
  const controller = new AbortController();
  const run = async () => {
    await previous?.done;
    if (controller.signal.aborted) return;
    let issue;
    if (id === null || id === true) {
      const reconnect = id === true;
      setStatus(reconnect ? 'Reconnecting terminal…' : 'Detaching terminal…');
      try {
        await invoke(reconnect ? 'terminal_reconnect' : 'terminal_detach');
      } catch (error) {
        issue = `Could not ${reconnect ? 'reconnect' : 'detach'}: ${error}`;
      }
    } else if (id !== undefined) {
      setStatus('Checking tmux session…');
      try {
        // The attach returns the rows it already listed, so the roster's
        // activity samples are read after the attachment without a second call.
        const rows = await invoke('terminal_attach', { id });
        if (rows) setRows(JSON.stringify(rows));
      } catch (error) {
        // A failed attach must not fall through to the backend's current
        // attachment, which may be a different session under this pane.
        setStatus(`Could not attach: ${error}`);
        setCanAttach(true);
        setCanDetach(true, true);
        return;
      }
    }
    try {
      await openTerminal(container, setStatus, setCanAttach, setCanDetach, controller.signal, issue);
    } catch (error) {
      if (!controller.signal.aborted) setStatus(issue ?? `Terminal unavailable: ${error}`);
    }
  };
  active = { controller, done: run() };
  await active.done;
}
