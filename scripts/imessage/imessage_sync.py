"""Sync iMessage conversations from the macOS Messages database into an
OKF v0.2 knowledge bundle: one directory per conversation containing an
append-only `messages.md` with YAML frontmatter.

Reads chat.db strictly read-only. Incremental state (last synced message
ROWID) lives in `.sync_state.json` at the bundle root.
"""
import inspect
import json
import hashlib
import os
import re
import sqlite3
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

VERSION = "0.1"
APPLE_EPOCH = 978307200  # 2001-01-01 00:00:00 UTC in unix seconds

# Tapbacks (2000-2005) and their removals (3000-3005) are not synced.
_NORMAL_ASSOC_TYPES = (0, None)

HEADER_PREFIX = "### ["

# A source app that stops running freezes its database, and an exporter with
# nothing to export looks identical to a healthy one. Report the age so a cold
# source is visible in the job's own log instead of being silent for weeks.
SOURCE_STALE_AFTER_S = 6 * 3600


def source_staleness(db_path, now=None, threshold=SOURCE_STALE_AFTER_S):
    """Seconds since `db_path` was written when that exceeds `threshold`.

    None when the source is fresh or unreadable — the caller reports staleness,
    it does not diagnose a missing file.
    """
    import os
    import time
    try:
        age = (now if now is not None else time.time()) - os.path.getmtime(db_path)
    except OSError:
        return None
    return age if age > threshold else None


# Link previews (rich URL cards) arrive as attachments but hold no media worth
# storing: uploading them cost more than half of every queue drain.
SKIP_ATTACHMENT_SUFFIXES = (".pluginpayloadattachment",)

# iPhone photos arrive as HEIC, which the drafting models cannot open. With a
# converter configured they are uploaded as JPEG instead (#2332).
CONVERT_SUFFIXES = (".heic", ".heif")


def heic_to_jpeg(src, dest):
    """Convert with macOS `sips`. True when `dest` was written."""
    import subprocess
    dest = Path(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    partial = dest.with_name(dest.name + ".part")
    try:
        done = subprocess.run(
            ["sips", "-s", "format", "jpeg", str(src), "--out", str(partial)],
            capture_output=True, timeout=30)
    except (OSError, subprocess.SubprocessError):
        done = None
    if done is None or done.returncode != 0 or not partial.exists() or partial.stat().st_size == 0:
        partial.unlink(missing_ok=True)
        return False
    partial.replace(dest)
    return True


def export_convert_dir(convert_dir, state_path):
    """Converted copies of one export live in a subdirectory of their own,
    named after its state file. Sweeping copies after a drain must not delete
    a copy that another bundle sharing the cache still has queued."""
    digest = hashlib.sha256(str(Path(state_path).resolve()).encode()).hexdigest()
    return Path(convert_dir) / digest[:16]


def converted_attachment(local, att_id, name, converter, convert_dir):
    """(path, name) of a JPEG copy of a HEIC attachment, or None when it is
    not one, no converter is configured, or the conversion failed (the
    original is then uploaded as before)."""
    if not converter or not convert_dir or local.suffix.lower() not in CONVERT_SUFFIXES:
        return None
    new_name = Path(name or local.name).stem + ".jpg"
    dest = Path(convert_dir) / f"{att_id}-{slugify(new_name)}"
    if (dest.exists() and dest.stat().st_size > 0) or converter(local, dest):
        return dest, new_name
    return None


UPLOAD_WORKERS = 8      # one `aws s3 cp` per file; the cold start dominates
UPLOAD_BUDGET_S = 90.0  # leave the queue for the next run rather than overrun it


def is_uploadable(path):
    """False for attachments that are metadata rather than media."""
    return not str(path).lower().endswith(SKIP_ATTACHMENT_SUFFIXES)


def _accepts(uploader, keyword):
    """True when the uploader accepts `keyword`: `deadline` lets a slow file be
    cut off by the run's budget rather than its own per-file timeout, `report`
    routes its failure text through the drain's collapsing."""
    try:
        return keyword in inspect.signature(uploader).parameters
    except (TypeError, ValueError):
        return False


def collapse_failures(failures):
    """One line per distinct cause, in first-seen order, counting the files
    that hit it.

    A hot error loop — every attachment denied the same way on every run —
    once wrote 426k identical lines into a 112 MB sync log (#1431). Counting
    them bounds the volume while keeping a second, different cause visible.
    """
    grouped = {}
    for key, cause in failures:
        first, count = grouped.get(cause, (key, 0))
        grouped[cause] = (first, count + 1)
    lines = []
    for cause, (key, count) in grouped.items():
        repeats = f" ({count} files, same cause)" if count > 1 else ""
        lines.append(f"upload failed, will retry{repeats}: {key}: {cause}")
    return lines


def drain_uploads(items, bucket, uploader, exists=None, workers=UPLOAD_WORKERS,
                  deadline=None):
    """Upload `items` ({'path','key'}) in parallel; return those still pending,
    in their original order.

    An item is dropped only when it uploaded or its file is gone. Anything not
    attempted — because the deadline passed — stays queued, so a run that is out
    of time costs progress, never data.
    """
    exists = exists or (lambda path: Path(path).exists())
    live = [item for item in items if exists(item["path"])]
    if not live:
        return []

    def attempt(item):
        """(uploaded, cause) — `cause` is None when there is nothing to say."""
        if deadline is not None and time.monotonic() >= deadline:
            return False, None
        reported = []
        kwargs = {}
        if _accepts(uploader, "deadline"):
            kwargs["deadline"] = deadline
        if _accepts(uploader, "report"):
            kwargs["report"] = reported.append
        try:
            ok = bool(uploader(item["path"], bucket, item["key"], **kwargs))
        except Exception as error:
            # Never propagate: the caller saves the ROWID cursor after this
            # returns, and losing it would re-append messages already written.
            return False, str(error)
        return ok, (reported[0] if reported and not ok else None)

    with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        done = list(pool.map(attempt, live))
    failures = [(item["key"], cause)
                for item, (_, cause) in zip(live, done) if cause is not None]
    # Grouped after the drain, in queue order, so the lines read the same
    # however the pool interleaved the attempts.
    for line in collapse_failures(failures):
        print(line, file=sys.stderr)
    return [item for item, (ok, _) in zip(live, done) if not ok]


def apple_time_to_iso(raw):
    """Apple stores message.date as ns since 2001-01-01 (seconds on
    pre-High-Sierra databases). Returns local ISO-8601 with UTC offset."""
    if not raw:
        return None
    seconds = raw / 1_000_000_000 if abs(raw) > 1e12 else raw
    dt = datetime.fromtimestamp(seconds + APPLE_EPOCH, tz=timezone.utc)
    return dt.astimezone().isoformat(timespec="seconds")


def newer_iso(current, candidate):
    """The later of two ISO-8601 timestamps, compared as instants so differing
    UTC offsets order correctly. Unparseable values ('unknown-time') never win,
    so an incremental run cannot regress a conversation's freshness cursor."""
    def instant(value):
        try:
            return datetime.fromisoformat(value)
        except (TypeError, ValueError):
            return None

    a, b = instant(current), instant(candidate)
    if b is None:
        return current
    if a is None:
        return candidate
    return candidate if b > a else current


def decode_attributed_body(blob):
    """Best-effort extraction of message text from the typedstream blob
    modern macOS uses when message.text is NULL. Returns None whenever the
    blob doesn't match the known layout — never partial garbage."""
    if not blob:
        return None
    idx = blob.find(b"NSString")
    if idx == -1:
        return None
    idx += len(b"NSString") + 5  # class metadata bytes before the length
    if idx >= len(blob):
        return None
    length = blob[idx]
    idx += 1
    if length == 0x81:  # two-byte little-endian length follows
        if idx + 2 > len(blob):
            return None
        length = int.from_bytes(blob[idx:idx + 2], "little")
        idx += 2
    data = blob[idx:idx + length]
    if not data:
        return None
    return data.decode("utf-8", errors="replace")


def escape_body(text):
    """Message lines that would parse as an entry header get a leading
    backslash, keeping `### [` unambiguous for consumers."""
    return "\n".join(
        "\\" + line if line.startswith(HEADER_PREFIX) else line
        for line in text.split("\n")
    )


def slugify(name):
    slug = re.sub(r"[^A-Za-z0-9+@._-]", "_", name)
    if slug in ("", ".", ".."):
        return "chat-" + hashlib.sha256(name.encode()).hexdigest()[:16]
    return slug


def _atomic_text(path, text):
    """Readers see a complete index/cursor, even if a write is interrupted."""
    path = Path(path)
    fd, temporary = tempfile.mkstemp(dir=path.parent, prefix=".imessage-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as stream:
            stream.write(text)
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)


def load_contacts(db_paths):
    """Build {handle_key: display name} from macOS AddressBook databases.
    Phone keys are digit-only (full and last-10); email keys lowercase.
    Unreadable databases are skipped — contacts are best-effort."""
    contacts = {}

    def name_of(first, last, org):
        return " ".join(p for p in (first, last) if p).strip() or org

    for path in db_paths:
        try:
            con = sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True)
            cur = con.cursor()
            for first, last, org, number in cur.execute(
                "SELECT r.ZFIRSTNAME, r.ZLASTNAME, r.ZORGANIZATION,"
                " p.ZFULLNUMBER FROM ZABCDPHONENUMBER p"
                " JOIN ZABCDRECORD r ON r.Z_PK = p.ZOWNER"
            ):
                name = name_of(first, last, org)
                digits = re.sub(r"\D", "", number or "")
                if name and digits:
                    contacts.setdefault(digits, name)
                    if len(digits) >= 10:
                        contacts.setdefault(digits[-10:], name)
            for first, last, org, addr in cur.execute(
                "SELECT r.ZFIRSTNAME, r.ZLASTNAME, r.ZORGANIZATION,"
                " e.ZADDRESS FROM ZABCDEMAILADDRESS e"
                " JOIN ZABCDRECORD r ON r.Z_PK = e.ZOWNER"
            ):
                name = name_of(first, last, org)
                if name and addr:
                    contacts.setdefault(addr.lower(), name)
            con.close()
        except sqlite3.Error:
            continue
    return contacts


def resolve_name(contacts, handle):
    if not contacts or not handle:
        return None
    if "@" in handle:
        return contacts.get(handle.lower())
    digits = re.sub(r"\D", "", handle)
    if digits in contacts:
        return contacts[digits]
    if len(digits) >= 10:
        return contacts.get(digits[-10:])
    return None


def _yq(value):
    """Single-quoted YAML scalar."""
    return "'" + str(value).replace("'", "''") + "'"


def _load_json(path, default):
    path = Path(path)
    if path.exists():
        return json.loads(path.read_text())
    return default


def _participants(cur, chat_rowid):
    rows = cur.execute(
        "SELECT h.id FROM chat_handle_join j"
        " JOIN handle h ON h.ROWID = j.handle_id"
        " WHERE j.chat_id = ? ORDER BY h.id",
        (chat_rowid,),
    ).fetchall()
    return [r[0] for r in rows]


def _attachments(cur, message_rowid):
    return cur.execute(
        "SELECT a.ROWID, a.mime_type, a.transfer_name, a.filename"
        " FROM message_attachment_join j"
        " JOIN attachment a ON a.ROWID = j.attachment_id"
        " WHERE j.message_id = ?",
        (message_rowid,),
    ).fetchall()


def attachment_key(conv_dir, attachment_rowid, name):
    """S3 key mirroring the repo layout: conversations/<dir>/attachments/."""
    return (
        f"conversations/{conv_dir}/attachments/"
        f"{attachment_rowid}-{slugify(name or 'file')}"
    )


def build_backfill_plan(db_path, index):
    """(local_path, s3_key) for every attachment in the database, keyed by
    the conversation directory recorded in index.json."""
    con = sqlite3.connect(Path(db_path).resolve().as_uri() + "?mode=ro", uri=True)
    plan, seen = [], set()
    for att_id, name, filename, identifier in con.execute(
        "SELECT a.ROWID, a.transfer_name, a.filename, c.chat_identifier"
        " FROM attachment a"
        " JOIN message_attachment_join j ON j.attachment_id = a.ROWID"
        " JOIN chat_message_join cmj ON cmj.message_id = j.message_id"
        " JOIN chat c ON c.ROWID = cmj.chat_id"
        " ORDER BY a.ROWID"
    ):
        if att_id in seen or not filename:
            continue
        seen.add(att_id)
        ident = slugify(identifier)
        conv_dir = index.get(ident, {}).get("dir", ident)
        plan.append((
            str(Path(filename).expanduser()),
            attachment_key(conv_dir, att_id, name),
        ))
    con.close()
    return plan


def _naming(ident, display_name, service, participants, contacts, index):
    """Compute title, description, and directory for a conversation.
    Groups keep their stable id as directory; DMs use the contact name
    when one resolves. Collisions get an identifier suffix."""
    is_group = ident.startswith("chat") or len(participants) > 1
    if is_group:
        title = display_name or ", ".join(
            sorted(resolve_name(contacts, p) or p for p in participants)
        ) or ident
        dirname = ident
        desc = f"Group conversation '{title}'"
    else:
        handle = participants[0] if participants else ident
        name = resolve_name(contacts, handle)
        title = name or display_name or ident
        dirname = slugify(title) if name else ident
        if not re.search(r"[A-Za-z0-9]", dirname):
            dirname = ident
        desc = f"Conversation with {title}"
    taken = {e["dir"] for k, e in index.items() if k != ident}
    if dirname in taken:
        dirname = f"{dirname}-{slugify(ident)[-4:]}"
    return {
        "title": title,
        "description": f"{desc} over {service or 'iMessage'}",
        "dir": dirname,
    }


def _rewrite_frontmatter(md_path, info):
    text = md_path.read_text()
    if not text.startswith("---\n"):
        return
    end = text.index("\n---\n", 4) + len("\n---\n")
    md_path.write_text(_frontmatter(info) + text[end:])


def _migrate(out_dir, index, contacts):
    """Re-resolve names for every known conversation, renaming directories
    and refreshing frontmatter when a contact name (dis)appears."""
    for ident, entry in index.items():
        naming = _naming(
            ident, entry.get("display_name"), entry.get("service"),
            entry.get("participants", []), contacts, index,
        )
        if naming["dir"] == entry["dir"] and naming["title"] == entry["title"]:
            continue
        old = out_dir / "conversations" / entry["dir"]
        new = out_dir / "conversations" / naming["dir"]
        if old != new and old.exists():
            old.rename(new)
        entry.update(naming)
        entry["path"] = f"conversations/{entry['dir']}/messages.md"
        md_path = new / "messages.md"
        if md_path.exists():
            _rewrite_frontmatter(md_path, entry)


def _effective_service(message_service, chat_service):
    """#2283: the service of a conversation is the one its latest message
    used. macOS keeps `chat.service_name` as the service the thread started
    on, so it is only a fallback."""
    return message_service or chat_service or "iMessage"


def _set_service(out_dir, entry, service):
    """Record `service` on an index entry, keeping the description and the
    messages.md frontmatter in step. Returns True when anything changed."""
    old = entry.get("service")
    if old == service:
        return False
    entry["service"] = service
    desc = entry.get("description")
    if desc and old and desc.endswith(f" over {old}"):
        entry["description"] = desc[: -len(old)] + service
    md_path = out_dir / "conversations" / entry.get("dir", "") / "messages.md"
    if (entry.get("dir") and md_path.exists()
            and all(k in entry for k in ("title", "identifier", "participants"))):
        _rewrite_frontmatter(md_path, entry)
    return True


def _latest_services(cur):
    """Map each conversation identifier to the service of its latest normal
    message, across every chat row sharing that identifier."""
    normal = " OR ".join(
        "m.associated_message_type IS NULL" if t is None
        else f"m.associated_message_type = {int(t)}"
        for t in _NORMAL_ASSOC_TYPES
    )
    latest = {}
    for identifier, message_service, chat_service in cur.execute(
        "SELECT chat_identifier, service, service_name FROM ("
        " SELECT c.chat_identifier, m.service, c.service_name,"
        "  ROW_NUMBER() OVER (PARTITION BY c.chat_identifier"
        "   ORDER BY m.date DESC, m.ROWID DESC) AS rn"
        " FROM message m"
        " JOIN chat_message_join cmj ON cmj.message_id = m.ROWID"
        " JOIN chat c ON c.ROWID = cmj.chat_id"
        f" WHERE {normal}"
        ") WHERE rn = 1"
    ):
        if identifier:
            latest[slugify(identifier)] = _effective_service(
                message_service, chat_service)
    return latest


def _frontmatter(info):
    lines = ["---", "type: iMessage Conversation"]
    lines.append(f"title: {_yq(info['title'])}")
    lines.append(f"description: {_yq(info['description'])}")
    lines.append(f"resource: imessage://chat/{info['identifier']}")
    lines.append(f"chat_identifier: {_yq(info['identifier'])}")
    lines.append(f"service: {info['service']}")
    lines.append("participants:")
    for p in info["participants"]:
        lines.append(f"  - {_yq(p)}")
    lines.append("---")
    return "\n".join(lines) + "\n"


def _write_indexes(out_dir, index):
    conv_dir = out_dir / "conversations"
    conv_dir.mkdir(parents=True, exist_ok=True)
    _atomic_text(conv_dir / "index.json",
        json.dumps(index, indent=2, sort_keys=True, ensure_ascii=False) + "\n"
    )
    lines = [
        "---",
        "type: Directory Index",
        "title: 'Conversations'",
        "---",
        "",
        "# Conversations",
        "",
    ]
    for ident in sorted(index, key=lambda k: index[k]["title"].lower()):
        info = index[ident]
        who = ", ".join(info["participants"]) or ident
        lines.append(
            f"- [{info['title']}](/conversations/{info['dir']}/messages.md)"
            f" — {who}"
        )
    _atomic_text(conv_dir / "index.md", "\n".join(lines) + "\n")

    root = [
        "---",
        "okf_version: '0.2'",
        "type: Knowledge Bundle",
        "title: 'iMessage Archive'",
        "description: 'iMessage conversations synced from macOS, one directory per conversation.'",
        "---",
        "",
        "# iMessage Archive",
        "",
        f"{len(index)} conversations under [conversations/](/conversations/index.md).",
        "",
        "Each conversation is an append-only `messages.md`. Entries look like:",
        "",
        "```",
        "### [2026-08-26T14:32:05-04:00] me",
        "message text",
        "```",
        "",
        "`me` is the archive owner; other senders are phone numbers or email",
        "addresses. Body lines beginning with `### [` are escaped with `\\`.",
    ]
    _atomic_text(out_dir / "index.md", "\n".join(root) + "\n")


def build_link_tree(plan, staging_dir):
    """Stage (local_path, key) pairs as a symlink tree under staging_dir so
    one `aws s3 sync` can upload everything in parallel. Keys drop their
    leading 'conversations/' (the sync targets that prefix). Missing local
    files are skipped. Returns the number of links staged."""
    staging_dir = Path(staging_dir)
    staged = 0
    for path, key in plan:
        src = Path(path)
        if not src.exists():
            continue
        rel = key.removeprefix("conversations/")
        dest = staging_dir / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        if dest.is_symlink() or dest.exists():
            dest.unlink()
        dest.symlink_to(src)
        staged += 1
    return staged


def sync(db_path, out_dir, state_path, contacts=None, s3=None):
    """Append messages newer than the stored ROWID to their conversation
    files. Returns counts: {'messages': n, 'conversations': n}.

    s3 = {'bucket': str, 'uploader': callable(path, bucket, key) -> bool}
    enables attachment upload; failed uploads are retried on later runs via
    state['pending_uploads'] (references are written up front — keys are
    deterministic)."""
    out_dir = Path(out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    state = _load_json(state_path, {"last_rowid": 0})
    index = _load_json(out_dir / "conversations" / "index.json", {})

    pending = [item for item in state.get("pending_uploads", [])
               if is_uploadable(item["path"])]
    convert_dir = (export_convert_dir(s3["convert_dir"], state_path)
                   if s3 and s3.get("convert_dir") else None)

    for ident, entry in index.items():
        entry.setdefault("dir", ident)
        if "display_name" not in entry:
            # legacy entries stored display_name only as the title
            entry["display_name"] = (
                entry["title"]
                if ident.startswith("chat") and entry["title"] != ident
                else None
            )
    renamed = False
    if contacts:
        before = {k: (e["dir"], e["title"]) for k, e in index.items()}
        _migrate(out_dir, index, contacts)
        renamed = any(
            (e["dir"], e["title"]) != before[k] for k, e in index.items()
        )

    con = sqlite3.connect(Path(db_path).resolve().as_uri() + "?mode=ro", uri=True)
    cur = con.cursor()
    # The chat guid is the only way to address a group when sending (#1308).
    # Copied verbatim from chat.db, never built: macOS 26 uses `any;…`.
    guids = {}
    for identifier, guid in cur.execute("SELECT chat_identifier, guid FROM chat"):
        if identifier and guid:
            guids.setdefault(slugify(identifier), guid)
    for ident, entry in index.items():
        if not entry.get("chat_guid") and guids.get(ident):
            entry["chat_guid"] = guids[ident]
            renamed = True  # the index must be rewritten
    # #2283: refresh every known conversation's service on every run, so a
    # thread that moved between iMessage and SMS/RCS is corrected even
    # when no new message arrives.
    latest = _latest_services(cur)
    for ident, entry in index.items():
        if ident in latest and _set_service(out_dir, entry, latest[ident]):
            renamed = True
    rows = cur.execute(
        "SELECT m.ROWID, m.text, m.attributedBody, m.date, m.is_from_me,"
        " h.id, c.ROWID, c.chat_identifier, c.display_name, c.service_name,"
        " m.cache_has_attachments, m.associated_message_type, m.service"
        " FROM message m"
        " JOIN chat_message_join cmj ON cmj.message_id = m.ROWID"
        " JOIN chat c ON c.ROWID = cmj.chat_id"
        " LEFT JOIN handle h ON h.ROWID = m.handle_id"
        " WHERE m.ROWID > ?"
        " ORDER BY m.date, m.ROWID",
        (state["last_rowid"],),
    ).fetchall()

    written = 0
    touched = set()
    last_rowid = state["last_rowid"]

    for (rowid, text, blob, date, is_from_me, handle, chat_rowid,
         identifier, display_name, chat_service, has_attach, assoc_type,
         message_service) in rows:
        last_rowid = max(last_rowid, rowid)
        if assoc_type not in _NORMAL_ASSOC_TYPES:
            continue

        body = text or decode_attributed_body(blob)
        attachments = _attachments(cur, rowid) if has_attach else []
        if not body and not attachments:
            continue

        ident = slugify(identifier)
        service = _effective_service(message_service, chat_service)
        if ident not in index:
            participants = _participants(cur, chat_rowid)
            entry = {
                "identifier": ident,
                "display_name": display_name or None,
                "service": service,
                "participants": participants,
            }
            if guids.get(ident):
                entry["chat_guid"] = guids[ident]
            entry.update(_naming(
                ident, display_name, service, participants, contacts, index,
            ))
            entry["path"] = f"conversations/{entry['dir']}/messages.md"
            index[ident] = entry
        else:
            # Rows arrive oldest first, so the last appended message wins.
            _set_service(out_dir, index[ident], service)

        conv_dir = out_dir / "conversations" / index[ident]["dir"]
        md_path = conv_dir / "messages.md"
        if not md_path.exists():
            conv_dir.mkdir(parents=True, exist_ok=True)
            md_path.write_text(_frontmatter(index[ident]))

        attach_lines = []
        for att_id, mime, name, filename in attachments:
            local = Path(filename).expanduser() if filename else None
            if s3 and local and local.exists() and is_uploadable(local):
                converted = converted_attachment(
                    local, att_id, name, s3.get("converter"), convert_dir)
                if converted:
                    local, name = converted
                    mime = "image/jpeg"
            line = f"[attachment: {mime or 'unknown'} {name or 'unnamed'}"
            if s3 and local and local.exists() and is_uploadable(local):
                key = attachment_key(index[ident]["dir"], att_id, name)
                line += f" s3://{s3['bucket']}/{key}"
                # Queued, not uploaded inline: the drain at the end of this
                # function is parallel and bounded, so one slow file cannot
                # stall the whole export.
                pending.append({"path": str(local), "key": key})
            attach_lines.append(line + "]")

        sender = "me" if is_from_me else (handle or "unknown")
        when = apple_time_to_iso(date) or "unknown-time"
        parts = []
        if body:
            parts.append(escape_body(body))
        parts.extend(attach_lines)
        entry = f"\n{HEADER_PREFIX}{when}] {sender}\n" + "\n".join(parts) + "\n"
        with md_path.open("a") as f:
            f.write(entry)
        # #1429 — recall reads this to tell "no match" from "the archive
        # stopped here"; it must come from a message, never from synced_at.
        cursor = newer_iso(index[ident].get("newest_entry"), when)
        if cursor is not None:
            index[ident]["newest_entry"] = cursor
        written += 1
        touched.add(ident)

    con.close()

    if written or renamed or not (out_dir / "index.md").exists():
        _write_indexes(out_dir, index)

    state["last_rowid"] = last_rowid
    # One bounded, parallel drain per run, after this run's attachments joined
    # the queue: retries and new files share the same budget.
    if s3 and pending:
        pending = drain_uploads(
            pending, s3["bucket"], s3["uploader"],
            deadline=time.monotonic() + UPLOAD_BUDGET_S)

    # Converted copies are only needed until they are uploaded. Sweeping this
    # export's own subdirectory runs even without a converter configured, so a
    # copy queued by an earlier run is cleaned up once it uploads.
    if convert_dir and convert_dir.is_dir():
        waiting = {item["path"] for item in pending}
        for copy in convert_dir.iterdir():
            if str(copy) not in waiting:
                copy.unlink(missing_ok=True)

    state["pending_uploads"] = pending
    state["synced_at"] = datetime.now().astimezone().isoformat(timespec="seconds")
    Path(state_path).parent.mkdir(parents=True, exist_ok=True)
    _atomic_text(state_path, json.dumps(state, indent=2) + "\n")

    return {"messages": written, "conversations": len(touched)}
