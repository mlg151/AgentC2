"""Read bounded provider metadata without returning transcript contents."""
import datetime
import json
import math
import os
from pathlib import Path
import re
import sqlite3
import stat
import time

MAX_TAIL = 2 * 1024 * 1024
SESSION_ID = re.compile(r"[a-fA-F0-9-]{36}\Z")

def _text(value, limit=200):
    if not isinstance(value, str):
        return None
    value = " ".join(value.split())[:limit]
    return value or None


def _first(mapping, keys):
    if not isinstance(mapping, dict):
        return None
    for key in keys:
        if key in mapping and mapping[key] is not None:
            return mapping[key]
    return None


def _dict(value):
    return value if isinstance(value, dict) else {}


def _timestamp(value):
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return float(value) if math.isfinite(value) else None
    return epoch(value)


def _iso_time(value):
    try:
        return datetime.datetime.fromtimestamp(value, datetime.timezone.utc).isoformat().replace("+00:00", "Z")
    except (TypeError, ValueError, OverflowError, OSError):
        return None


def _header_number(value):
    if isinstance(value, bool):
        return None
    try:
        parsed = float(value)
    except (TypeError, ValueError, OverflowError):
        return None
    return parsed if math.isfinite(parsed) and parsed >= 0 else None


def parse_usage_headers(headers, status=None):
    """Return only bounded rate-limit metadata; never return header values.

    Provider logs variously contain a header mapping or raw HTTP header lines.
    Both forms are accepted, but authorization, cookie, and other arbitrary
    headers are deliberately ignored.
    """
    if isinstance(headers, str):
        raw = headers
        headers = {}
        for line in raw.splitlines():
            if ":" not in line:
                continue
            key, value = line.split(":", 1)
            headers[key.strip()] = value.strip()
        if status is None:
            lines = raw.splitlines()
            match = re.search(r"\b(\d{3})\b", lines[0] if lines else "")
            status = match.group(1) if match else None
    if headers is None:
        headers = {}
    if not isinstance(headers, dict):
        return None
    values = {str(key).lower(): value for key, value in headers.items()}
    def header(name):
        return values.get(name)
    try:
        status = int(status)
    except (TypeError, ValueError, OverflowError):
        status = None
    remaining = _header_number(header("x-ratelimit-remaining"))
    limit = _header_number(header("x-ratelimit-limit"))
    used = _header_number(header("x-ratelimit-used"))
    retry = _header_number(header("retry-after"))
    reset_value = header("x-ratelimit-reset")
    reset_after = _header_number(header("x-ratelimit-reset-after"))
    reset_at = None
    if reset_value is not None:
        reset_number = _header_number(reset_value)
        if reset_number is not None:
            if reset_number > 100_000_000_000:
                reset_number /= 1000
            reset_at = _iso_time(reset_number)
        else:
            parsed_reset = epoch(reset_value)
            reset_at = _iso_time(parsed_reset) if parsed_reset is not None else None
    if reset_at is None and retry is None:
        retry = reset_after
    limited = status == 429 or remaining == 0
    if not limited and not any(value is not None for value in (remaining, limit, used, retry, reset_at)):
        return None
    result = {"limited": limited}
    for key, value in (("remaining", remaining), ("limit", limit), ("used", used), ("retryAfter", retry)):
        if value is not None:
            result[key] = value
    if reset_at is not None:
        result["resetAt"] = reset_at
    return result


def rate_limit_from_items(items):
    latest = None
    def is_limit(value):
        if isinstance(value, dict):
            value = _first(value, ("code", "signature", "label", "type"))
        return isinstance(value, str) and value.strip().lower() in {
            "429", "rate_limit", "rate-limit", "api:rate_limit", "provider api rate_limit",
        }
    for item in items:
        if not isinstance(item, dict):
            continue
        data = _dict(item.get("data"))
        payload = _dict(data.get("payload"))
        for source in (item, data, payload):
            response = _dict(source.get("response"))
            status = _first(source, ("status", "statusCode", "status_code")) or response.get("status")
            headers = _first(source, ("headers", "responseHeaders", "response_headers"))
            if headers is None:
                headers = _first(response, ("headers", "responseHeaders", "response_headers"))
            if headers is None:
                headers = _first(_dict(source.get("message")), ("headers", "responseHeaders"))
            parsed = parse_usage_headers(headers, status)
            if parsed and parsed.get("limited"):
                latest = parsed
            failure = _first(source, ("failureSignature", "failure_signature", "failureLabel", "failure_label", "error", "code"))
            if is_limit(failure):
                latest = {**(latest or {}), "limited": True}
    return latest


def _usage_sample(item, provider):
    if not isinstance(item, dict) or item.get("isSidechain"):
        return None
    message = _dict(item.get("message"))
    if message.get("isSidechain"):
        return None
    payload = _dict(item.get("payload"))
    info = _dict(payload.get("info"))
    usage = next((candidate for candidate in (
        _dict(item.get("usage")), _dict(item.get("token_usage")),
        _dict(message.get("usage")), _dict(info.get("last_token_usage")),
        _dict(payload.get("usage")), _dict(info.get("total_token_usage")),
    ) if candidate), {})
    if not usage and item.get("type") in ("usage", "token_usage", "cost"):
        usage = item
    at_value = _first(item, ("timestamp", "at", "created_at", "createdAt", "time"))
    if at_value is None:
        at_value = _first(message, ("timestamp", "at", "created_at", "createdAt"))
    at = _timestamp(at_value)
    sampled_at = _iso_time(at) if at is not None else None
    if sampled_at is None:
        return None
    model = _text(_first(item, ("model", "model_id", "modelId")) or _first(message, ("model", "model_id", "modelId")) or _first(info, ("model", "model_id", "modelId")) or _first(usage, ("model", "model_id", "modelId")))
    project = _text(_first(item, ("project", "cwd", "working_directory", "workingDirectory")) or _first(message, ("project", "cwd", "working_directory", "workingDirectory")) or _first(_dict(item.get("session")), ("project", "cwd", "working_directory", "workingDirectory")), 500)
    input_tokens = number(_first(usage, ("input_tokens", "inputTokens")))
    output_tokens = number(_first(usage, ("output_tokens", "outputTokens")))
    cache_creation = number(_first(usage, ("cache_creation_input_tokens", "cacheCreationInputTokens")))
    cache_read = number(_first(usage, ("cache_read_input_tokens", "cacheReadInputTokens")))
    total_tokens = number(_first(usage, ("total_tokens", "totalTokens")))
    cache_components, cache_complete = [], True
    for keys, value in ((("cache_creation_input_tokens", "cacheCreationInputTokens"), cache_creation),
                        (("cache_read_input_tokens", "cacheReadInputTokens"), cache_read)):
        if any(key in usage for key in keys):
            cache_complete = cache_complete and value is not None
            cache_components.append(value)
    if total_tokens is None and input_tokens is not None and output_tokens is not None and cache_complete:
        total_tokens = input_tokens + output_tokens + sum(value for value in cache_components if value is not None)
    cost_value = _first(item, ("costUsd", "cost_usd", "totalCostUSD", "total_cost_usd"))
    if cost_value is None:
        cost_value = _first(message, ("costUsd", "cost_usd", "totalCostUSD", "total_cost_usd"))
    if isinstance(cost_value, dict):
        if str(cost_value.get("currency", "USD")).upper() == "USD":
            cost_value = cost_value.get("amount")
        else:
            cost_value = None
    cost = number(cost_value)
    if not any(value is not None for value in (input_tokens, output_tokens, total_tokens, cost)):
        return None
    return {
        "at": sampled_at, "provider": provider, "model": model, "project": project,
        "inputTokens": input_tokens, "outputTokens": output_tokens,
        "totalTokens": total_tokens, "costUsd": cost,
    }


def usage_samples(items, provider):
    """Extract per-event metrics without retaining transcript contents."""
    samples = []
    seen_messages = {}
    previous_total = None
    previous_cost = None
    cost_baseline_unknown = False
    token_baseline_unknown = False
    partial = False
    for item in items:
        if not isinstance(item, dict):
            continue
        kind = item.get("type")
        if kind == "agentc2.tail-truncated":
            previous_total = previous_cost = None
            cost_baseline_unknown = token_baseline_unknown = True
            partial = True
            continue
        if kind == "cost-state":
            cost = number(item.get("totalCostUSD")) if item.get("hasUnknownModelCost") is False else None
            at = _timestamp(_first(item, ("timestamp", "at", "created_at", "createdAt")))
            if cost is None:
                previous_cost = None
                cost_baseline_unknown = True
                partial = True
                continue
            if at is None:
                # A cumulative value without a usable timestamp cannot be
                # attributed to an event or used as the next delta baseline.
                previous_cost = None
                cost_baseline_unknown = True
                partial = True
                continue
            if cost_baseline_unknown:
                # The unknown interval prevents attributing the next cumulative
                # value to a single event; establish a new baseline instead.
                cost_baseline_unknown = False
                previous_cost = cost
                partial = True
                continue
            if previous_cost is not None and cost < previous_cost:
                previous_cost = cost
                partial = True
                continue
            delta = cost if previous_cost is None else cost - previous_cost
            if at is not None and (delta > 0 or previous_cost is None):
                sample = _usage_sample({"type": "usage", "timestamp": at, "costUsd": delta,
                                        "model": item.get("model"), "project": item.get("project"),
                                        "session": item.get("session")}, provider)
                if sample:
                    samples.append(sample)
            previous_cost = cost
            continue
        if kind == "event_msg":
            info = _dict(_dict(item.get("payload")).get("info"))
            total = number(_dict(info.get("total_token_usage")).get("total_tokens"))
            has_last = bool(_dict(info.get("last_token_usage")))
            if not has_last and total is None:
                previous_total = None
                token_baseline_unknown = True
                partial = True
                continue
        sample = _usage_sample(item, provider)
        if not sample:
            continue
        if kind == "assistant":
            message_id = _dict(item.get("message")).get("id")
            if isinstance(message_id, str) and message_id in seen_messages:
                continue
            if isinstance(message_id, str):
                seen_messages[message_id] = True
        if kind == "event_msg":
            if not has_last:
                if token_baseline_unknown:
                    previous_total = total
                    token_baseline_unknown = False
                    partial = True
                    continue
                if previous_total is not None and total < previous_total:
                    previous_total = total
                    partial = True
                    continue
                delta = total if previous_total is None else total - previous_total
                previous_total = total
                if delta <= 0:
                    continue
                sample["inputTokens"] = sample["outputTokens"] = None
                sample["totalTokens"] = delta
            elif total is not None:
                previous_total = total
                token_baseline_unknown = False
            else:
                token_baseline_unknown = True
                partial = True
        samples.append(sample)
    samples.sort(key=lambda sample: sample["at"] or "")
    if partial:
        for sample in samples:
            sample["partial"] = True
    # tail_json bounds the input; do not discard older samples from that tail.
    return samples


def parse_usage_log(lines, provider="claude"):
    """Parse JSONL usage/header records without retaining their contents."""
    items = []
    for line in lines:
        try:
            item = line if isinstance(line, dict) else json.loads(line)
        except (TypeError, ValueError, UnicodeDecodeError):
            continue
        if isinstance(item, dict):
            items.append(item)
    return {"usageSamples": usage_samples(items, provider), "rateLimit": rate_limit_from_items(items)}



def number(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value) and value >= 0 else None


def epoch(value):
    try:
        return datetime.datetime.fromisoformat(str(value).replace("Z", "+00:00")).timestamp()
    except (TypeError, ValueError, OverflowError):
        return None


def safe_file(path, root):
    try:
        resolved = path.resolve(strict=True)
        info = path.lstat()
        return (resolved.is_relative_to(root.resolve(strict=True)) and stat.S_ISREG(info.st_mode)
                and info.st_uid == os.getuid() and info.st_nlink == 1)
    except OSError:
        return False


def tail_json(path):
    with path.open("rb") as stream:
        size = stream.seek(0, 2)
        stream.seek(max(0, size - MAX_TAIL))
        if size > MAX_TAIL:
            stream.readline()
            # A cumulative counter before this point has no retained baseline.
            # usage_samples uses this marker to establish, not emit, that baseline.
            yield {"type": "agentc2.tail-truncated"}
        for raw in stream:
            if len(raw) > 256000:
                yield {"type": "agentc2.tail-truncated"}
                continue
            try:
                item = json.loads(raw)
                if isinstance(item, dict):
                    yield item
            except (UnicodeDecodeError, ValueError):
                yield {"type": "agentc2.tail-truncated"}
                continue


def token_rate(samples):
    recent = [(at, total) for at, total in samples if at is not None and total is not None and at >= time.time() - 60]
    if len(recent) < 2:
        return None
    recent.sort()
    span = recent[-1][0] - recent[0][0]
    delta = recent[-1][1] - recent[0][1]
    return round(delta * 60 / span, 1) if span >= 5 and delta >= 0 else None


def codex_telemetry(session_id, home):
    root = home / ".codex"
    db = root / "state_5.sqlite"
    if not db.is_file():
        return None
    try:
        conn = sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=1)
        row = conn.execute("SELECT rollout_path FROM threads WHERE id=?", (session_id,)).fetchone()
        conn.close()
        path = Path(row[0]) if row and row[0] else None
        if not path or not safe_file(path, root / "sessions"):
            return None
        items = list(tail_json(path))
        latest = None
        samples = []
        for item in items:
            payload = item.get("payload")
            if item.get("type") != "event_msg" or not isinstance(payload, dict) or payload.get("type") != "token_count":
                continue
            info = payload.get("info")
            if not isinstance(info, dict):
                continue
            latest = (epoch(item.get("timestamp")), info)
            total = info.get("total_token_usage") or {}
            samples.append((latest[0], number(total.get("total_tokens")) if isinstance(total, dict) else None))
        if not latest:
            return None
        at, info = latest
        usage = info.get("last_token_usage") or {}
        total = info.get("total_token_usage") or {}
        capacity = number(info.get("model_context_window"))
        used = number(usage.get("input_tokens")) if isinstance(usage, dict) else None
        context = {"usedTokens": used, "capacityTokens": capacity, "percent": round(used * 100 / capacity, 1)} if used is not None and capacity and capacity > 0 else None
        return {"sampledAt": at, "context": context, "totalTokens": number(total.get("total_tokens")) if isinstance(total, dict) else None,
                "tokensPerMinute": token_rate(samples), "costUsd": None, "costBasis": None, "source": "codex-rollout",
                "usageSamples": usage_samples(items, "codex"), "rateLimit": rate_limit_from_items(items)}
    except (OSError, sqlite3.Error, ValueError):
        return None


def claude_telemetry(session_id, home):
    root = home / ".claude" / "projects"
    try:
        path = next((candidate for candidate in root.glob(f"*/{session_id}.jsonl") if safe_file(candidate, root)), None)
        if not path:
            return None
        items = list(tail_json(path))
        messages = {}
        cost = None
        cost_current = False
        for item in items:
            if item.get("type") == "cost-state":
                cost = number(item.get("totalCostUSD")) if item.get("hasUnknownModelCost") is False else None
                cost_current = cost is not None
            if item.get("type") != "assistant" or item.get("isSidechain"):
                continue
            cost_current = False
            message = item.get("message") or {}
            if not isinstance(message, dict) or not isinstance(message.get("id"), str):
                continue
            usage = message.get("usage") or {}
            if not isinstance(usage, dict):
                continue
            parts = [number(usage.get(key)) for key in ("input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens")]
            if any(part is None for part in parts[:2]):
                continue
            at = epoch(item.get("timestamp"))
            count = sum(part or 0 for part in parts)
            previous = messages.get(message["id"])
            if not previous or count > previous[1]:
                messages[message["id"]] = (at, count)
        modified = path.stat().st_mtime
        recent = sorted((at, count) for at, count in messages.values() if at and at >= time.time() - 60)
        rate = None
        if len(recent) >= 2 and recent[-1][0] - recent[0][0] >= 5:
            rate = round(sum(count for _, count in recent) * 60 / (recent[-1][0] - recent[0][0]), 1)
        return {"sampledAt": modified, "context": None, "totalTokens": None, "tokensPerMinute": rate,
                "costUsd": cost if cost_current else None, "costBasis": "Claude-reported session estimate" if cost_current else None, "source": "claude-transcript-metadata",
                "usageSamples": usage_samples(items, "claude"), "rateLimit": rate_limit_from_items(items)}
    except (OSError, ValueError):
        return None


def provider_telemetry(provider, session_id, home=None):
    if provider not in ("codex", "claude"):
        return {"status": "unsupported", "context": None, "totalTokens": None, "tokensPerMinute": None,
                "costUsd": None, "costBasis": None, "sampledAt": None, "source": None, "usageSamples": [], "rateLimit": None}
    result = None
    if isinstance(session_id, str) and SESSION_ID.fullmatch(session_id):
        result = (codex_telemetry if provider == "codex" else claude_telemetry)(session_id, Path(home) if home else Path.home())
    if not result:
        return {"status": "unknown", "context": None, "totalTokens": None, "tokensPerMinute": None,
                "costUsd": None, "costBasis": None, "sampledAt": None, "source": None, "usageSamples": [], "rateLimit": None}
    timestamp = result["sampledAt"]
    result["status"] = "reported" if timestamp and time.time() - timestamp <= 120 else "stale"
    result["sampledAt"] = datetime.datetime.fromtimestamp(timestamp, datetime.timezone.utc).isoformat().replace("+00:00", "Z") if timestamp else None
    return result
