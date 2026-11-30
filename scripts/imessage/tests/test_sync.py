"""Tests for imessage_sync.

Fixture chat.db is built in-memory with the subset of Apple's schema the
sync reads, so tests run without Full Disk Access or real message data.
"""
import contextlib
import io
import json
import time
import sqlite3
import unittest
import tempfile
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from imessage_sync import (
    source_staleness,
    apple_time_to_iso,
    drain_uploads,
    is_uploadable,
    build_backfill_plan,
    build_link_tree,
    decode_attributed_body,
    escape_body,
    load_contacts,
    resolve_name,
    slugify,
    sync,
)

APPLE_EPOCH = 978307200  # 2001-01-01 UTC in unix seconds


def make_fixture_db(path):
    con = sqlite3.connect(path)
    cur = con.cursor()
    cur.executescript(
        """
        CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
        CREATE TABLE chat (
            ROWID INTEGER PRIMARY KEY, guid TEXT, chat_identifier TEXT,
            display_name TEXT, service_name TEXT
        );
        CREATE TABLE message (
            ROWID INTEGER PRIMARY KEY, guid TEXT, text TEXT,
            attributedBody BLOB, date INTEGER, is_from_me INTEGER,
            handle_id INTEGER, cache_has_attachments INTEGER DEFAULT 0,
            associated_message_type INTEGER DEFAULT 0, service TEXT
        );
        CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
        CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);
        CREATE TABLE attachment (
            ROWID INTEGER PRIMARY KEY, mime_type TEXT, transfer_name TEXT,
            filename TEXT
        );
        CREATE TABLE message_attachment_join (
            message_id INTEGER, attachment_id INTEGER
        );
        """
    )
    cur.execute("INSERT INTO handle VALUES (1, '+15551234567')")
    cur.execute("INSERT INTO handle VALUES (2, 'friend@example.com')")
    cur.execute(
        "INSERT INTO chat VALUES (1, 'iMessage;-;+15551234567', '+15551234567', NULL, 'iMessage')"
    )
    cur.execute(
        "INSERT INTO chat VALUES (2, 'iMessage;+;chat0001', 'chat0001', 'Ski Trip', 'iMessage')"
    )
    cur.execute("INSERT INTO chat_handle_join VALUES (1, 1)")
    cur.execute("INSERT INTO chat_handle_join VALUES (2, 1)")
    cur.execute("INSERT INTO chat_handle_join VALUES (2, 2)")
    con.commit()
    return con


def add_message(con, rowid, chat_id, text, date_ns, is_from_me, handle_id=1, **kw):
    con.execute(
        "INSERT INTO message (ROWID, guid, text, attributedBody, date, is_from_me,"
        " handle_id, cache_has_attachments, associated_message_type, service)"
        " VALUES (?,?,?,?,?,?,?,?,?,?)",
        (
            rowid, f"guid-{rowid}", text, kw.get("attributed_body"),
            date_ns, is_from_me, handle_id,
            kw.get("cache_has_attachments", 0),
            kw.get("associated_message_type", 0),
            kw.get("service", "iMessage"),
        ),
    )
    con.execute("INSERT INTO chat_message_join VALUES (?,?)", (chat_id, rowid))
    con.commit()


def ns(unix_seconds):
    return (unix_seconds - APPLE_EPOCH) * 1_000_000_000


def jpeg_converter(src, dest):
    """Stand-in for `sips`, writing a recognisable payload."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_bytes(b"jpeg from " + Path(src).read_bytes())
    return True


def make_contacts_db(path):
    """Minimal replica of the macOS AddressBook (.abcddb) schema."""
    con = sqlite3.connect(path)
    con.executescript(
        """
        CREATE TABLE ZABCDRECORD (
            Z_PK INTEGER PRIMARY KEY, ZFIRSTNAME TEXT, ZLASTNAME TEXT,
            ZORGANIZATION TEXT
        );
        CREATE TABLE ZABCDPHONENUMBER (
            Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER, ZFULLNUMBER TEXT
        );
        CREATE TABLE ZABCDEMAILADDRESS (
            Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER, ZADDRESS TEXT
        );
        """
    )
    con.execute("INSERT INTO ZABCDRECORD VALUES (1, 'John', 'Smith', NULL)")
    con.execute(
        "INSERT INTO ZABCDPHONENUMBER VALUES (1, 1, '+1 (555) 123-4567')"
    )
    con.execute("INSERT INTO ZABCDRECORD VALUES (2, NULL, NULL, 'Acme Corp')")
    con.execute(
        "INSERT INTO ZABCDEMAILADDRESS VALUES (1, 2, 'Friend@Example.com')"
    )
    con.commit()
    con.close()
    return path


class TestHelpers(unittest.TestCase):
    def test_apple_time_nanoseconds(self):
        # 2026-08-26 12:00:00 UTC
        iso = apple_time_to_iso(ns(1787745600))
        self.assertTrue(iso.startswith("2026-08-26T"))
        # must carry a UTC offset so the timestamp is unambiguous
        self.assertRegex(iso, r"[+-]\d{2}:\d{2}$")

    def test_apple_time_legacy_seconds(self):
        # pre-High-Sierra databases stored seconds, not nanoseconds
        iso = apple_time_to_iso(1787745600 - APPLE_EPOCH)
        self.assertTrue(iso.startswith("2026-08-26T"))

    def test_apple_time_zero_is_none(self):
        self.assertIsNone(apple_time_to_iso(0))

    def test_decode_attributed_body_single_byte_length(self):
        blob = b"junkNSString\x01\x94\x84\x01+\x05Hellojunk"
        self.assertEqual(decode_attributed_body(blob), "Hello")

    def test_decode_attributed_body_two_byte_length(self):
        text = b"x" * 300
        blob = (
            b"junkNSString\x01\x94\x84\x01+\x81" + (300).to_bytes(2, "little") + text
        )
        self.assertEqual(decode_attributed_body(blob), "x" * 300)

    def test_decode_attributed_body_garbage_is_none(self):
        # documented limitation: undecodable blobs yield None, not garbage
        self.assertIsNone(decode_attributed_body(b"\x00\x01\x02"))
        self.assertIsNone(decode_attributed_body(None))

    def test_escape_body_protects_header_pattern(self):
        body = "normal line\n### [2026-01-01T00:00:00+00:00] fake"
        escaped = escape_body(body)
        self.assertIn("\n\\### [", escaped)
        self.assertEqual(escape_body("plain"), "plain")

    def test_slugify(self):
        self.assertEqual(slugify("+15551234567"), "+15551234567")
        self.assertEqual(slugify("a b/c:d"), "a_b_c_d")
        self.assertEqual(slugify("friend@example.com"), "friend@example.com")


class TestContacts(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.contacts = load_contacts(
            [make_contacts_db(str(Path(self.tmp.name) / "ab.abcddb"))]
        )

    def tearDown(self):
        self.tmp.cleanup()

    def test_phone_resolves_despite_formatting(self):
        # stored as '+1 (555) 123-4567', handle arrives as '+15551234567'
        self.assertEqual(resolve_name(self.contacts, "+15551234567"), "John Smith")

    def test_email_resolves_case_insensitively(self):
        self.assertEqual(
            resolve_name(self.contacts, "friend@example.com"), "Acme Corp"
        )

    def test_unknown_handle_is_none(self):
        self.assertIsNone(resolve_name(self.contacts, "+19998887777"))
        self.assertIsNone(resolve_name(None, "+15551234567"))


DAY = 86400
T0 = 1782475200


class TestServiceFromLatestMessage(unittest.TestCase):
    """#2283: a conversation's service follows its latest normal message,
    not the service the chat row started on."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.db_path = str(self.root / "chat.db")
        self.out = self.root / "repo"
        self.state = self.out / ".sync_state.json"
        self.con = make_fixture_db(self.db_path)
        for hid, ident in ((10, "+15555550142"), (11, "+15555550143"),
                           (12, "+15555550144")):
            self.con.execute("INSERT INTO handle VALUES (?, ?)", (hid, ident))
        self.con.execute(
            "INSERT INTO chat VALUES (10, 'any;-;+15555550142', '+15555550142', NULL, 'SMS')")
        self.con.execute(
            "INSERT INTO chat VALUES (11, 'any;-;+15555550143', '+15555550143', NULL, 'SMS')")
        self.con.execute(
            "INSERT INTO chat VALUES (12, 'any;-;+15555550144', '+15555550144', NULL, 'iMessage')")
        for chat_id in (10, 11, 12):
            self.con.execute("INSERT INTO chat_handle_join VALUES (?, ?)",
                             (chat_id, chat_id))
        self.con.commit()

    def tearDown(self):
        self.con.close()
        self.tmp.cleanup()

    def _index(self):
        return json.loads((self.out / "conversations" / "index.json").read_text())

    def _mixed_thread(self):
        add_message(self.con, 100, 10, "a", ns(T0), 0, handle_id=10, service="SMS")
        add_message(self.con, 101, 10, "b", ns(T0 + DAY), 0, handle_id=10)
        add_message(self.con, 102, 10, "c", ns(T0 + 2 * DAY), 1, handle_id=10)

    def test_service_follows_latest_message_not_chat_service_name(self):
        self._mixed_thread()
        sync(self.db_path, self.out, self.state)
        entry = self._index()["+15555550142"]
        self.assertEqual(entry["service"], "iMessage")
        self.assertTrue(entry["description"].endswith(" over iMessage"))
        md = (self.out / "conversations" / entry["dir"] / "messages.md").read_text()
        self.assertIn("\nservice: iMessage\n", md)
        self.assertEqual(md.count("---\n"), 2)

    def test_sms_only_chat_stays_sms(self):
        add_message(self.con, 110, 11, "a", ns(T0), 0, handle_id=11, service="SMS")
        add_message(self.con, 111, 11, "b", ns(T0 + DAY), 1, handle_id=11, service="SMS")
        sync(self.db_path, self.out, self.state)
        self.assertEqual(self._index()["+15555550143"]["service"], "SMS")

    def test_service_downgrades_when_latest_message_is_sms(self):
        add_message(self.con, 120, 12, "a", ns(T0), 0, handle_id=12)
        add_message(self.con, 121, 12, "b", ns(T0 + DAY), 0, handle_id=12, service="SMS")
        sync(self.db_path, self.out, self.state)
        self.assertEqual(self._index()["+15555550144"]["service"], "SMS")

    def test_existing_entry_service_refreshes_without_new_messages(self):
        self._mixed_thread()
        sync(self.db_path, self.out, self.state)
        index = self._index()
        index["+15555550142"]["service"] = "SMS"
        (self.out / "conversations" / "index.json").write_text(json.dumps(index))
        state = json.loads(self.state.read_text())
        self.assertGreaterEqual(state["last_rowid"], 102)
        result = sync(self.db_path, self.out, self.state)
        self.assertEqual(result["messages"], 0)
        self.assertEqual(self._index()["+15555550142"]["service"], "iMessage")

    def test_service_falls_back_to_chat_service_name_when_message_service_null(self):
        add_message(self.con, 110, 11, "a", ns(T0), 0, handle_id=11, service=None)
        sync(self.db_path, self.out, self.state)
        self.assertEqual(self._index()["+15555550143"]["service"], "SMS")

    def test_tapback_does_not_decide_the_service(self):
        add_message(self.con, 110, 11, "a", ns(T0), 0, handle_id=11, service="SMS")
        add_message(self.con, 111, 11, "", ns(T0 + DAY), 0, handle_id=11,
                    service="iMessage", associated_message_type=2000)
        sync(self.db_path, self.out, self.state)
        index = self._index()
        index["+15555550143"]["service"] = "iMessage"
        (self.out / "conversations" / "index.json").write_text(json.dumps(index))
        sync(self.db_path, self.out, self.state)
        self.assertEqual(self._index()["+15555550143"]["service"], "SMS")


class TestSync(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.db_path = str(self.root / "chat.db")
        self.out = self.root / "repo"
        self.state = self.out / ".sync_state.json"
        self.con = make_fixture_db(self.db_path)

    def tearDown(self):
        self.con.close()
        self.tmp.cleanup()

    def read_md(self, ident):
        return (self.out / "conversations" / ident / "messages.md").read_text()

    def test_initial_sync_writes_messages_and_frontmatter(self):
        add_message(self.con, 1, 1, "hey there", ns(1782475200), 0)
        add_message(self.con, 2, 1, "hi!", ns(1782475260), 1)
        result = sync(self.db_path, self.out, self.state)
        self.assertEqual(result["messages"], 2)
        md = self.read_md("+15551234567")
        self.assertTrue(md.startswith("---\n"))
        self.assertIn("type: iMessage Conversation", md)
        self.assertIn("resource: imessage://chat/+15551234567", md)
        self.assertIn("chat_identifier: '+15551234567'", md)
        self.assertIn("- '+15551234567'", md)  # participants
        self.assertIn("] +15551234567\nhey there", md)
        self.assertIn("] me\nhi!", md)
        # chronological order
        self.assertLess(md.index("hey there"), md.index("hi!"))

    def test_incremental_sync_appends_only_new(self):
        add_message(self.con, 1, 1, "first", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        add_message(self.con, 2, 1, "second", ns(1782475300), 1)
        result = sync(self.db_path, self.out, self.state)
        self.assertEqual(result["messages"], 1)
        md = self.read_md("+15551234567")
        self.assertEqual(md.count("first"), 1)
        self.assertEqual(md.count("second"), 1)
        # frontmatter not duplicated on append
        self.assertEqual(md.count("---\n"), 2)

    def test_noop_sync(self):
        add_message(self.con, 1, 1, "only", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        result = sync(self.db_path, self.out, self.state)
        self.assertEqual(result["messages"], 0)

    def _index(self):
        return json.loads((self.out / "conversations" / "index.json").read_text())

    def test_index_includes_chat_guid_from_database(self):
        self.con.execute(
            "INSERT INTO chat VALUES (3, 'any;+;chat123', 'chat123', 'Crew', 'iMessage')"
        )
        self.con.execute("INSERT INTO chat_handle_join VALUES (3, 1)")
        self.con.execute("INSERT INTO chat_handle_join VALUES (3, 2)")
        add_message(self.con, 1, 3, "hi crew", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        self.assertEqual(self._index()["chat123"]["chat_guid"], "any;+;chat123")

    def test_existing_index_entries_gain_chat_guid_without_new_messages(self):
        add_message(self.con, 1, 1, "hello", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        index = self._index()
        for entry in index.values():
            entry.pop("chat_guid", None)
        (self.out / "conversations" / "index.json").write_text(json.dumps(index))
        sync(self.db_path, self.out, self.state)
        self.assertEqual(
            self._index()["+15551234567"]["chat_guid"],
            "iMessage;-;+15551234567",  # the fixture's legacy-form guid, copied verbatim
        )

    def test_group_chat_gets_own_dir_and_display_name(self):
        add_message(self.con, 1, 2, "who's driving?", ns(1782475200), 0, handle_id=2)
        sync(self.db_path, self.out, self.state)
        md = self.read_md("chat0001")
        self.assertIn("title: 'Ski Trip'", md)
        self.assertIn("] friend@example.com", md)

    def test_attributed_body_fallback_when_text_null(self):
        blob = b"streamtypedNSString\x01\x94\x84\x01+\x09from blob"
        add_message(self.con, 1, 1, None, ns(1782475200), 0, attributed_body=blob)
        sync(self.db_path, self.out, self.state)
        self.assertIn("from blob", self.read_md("+15551234567"))

    def test_attachment_noted(self):
        self.con.execute(
            "INSERT INTO attachment VALUES (1, 'image/jpeg', 'IMG_001.jpeg', NULL)"
        )
        add_message(
            self.con, 1, 1, None, ns(1782475200), 1, cache_has_attachments=1
        )
        self.con.execute("INSERT INTO message_attachment_join VALUES (1, 1)")
        self.con.commit()
        sync(self.db_path, self.out, self.state)
        self.assertIn("[attachment: image/jpeg IMG_001.jpeg]", self.read_md("+15551234567"))

    def add_attachment(self, rowid, msg_rowid, local_path, name="IMG_001.jpeg"):
        self.con.execute(
            "INSERT INTO attachment VALUES (?, 'image/jpeg', ?, ?)",
            (rowid, name, local_path),
        )
        self.con.execute(
            "INSERT INTO message_attachment_join VALUES (?, ?)",
            (msg_rowid, rowid),
        )
        self.con.commit()

    def test_attachment_uploaded_to_s3_and_referenced(self):
        local = self.root / "IMG_001.jpeg"
        local.write_bytes(b"jpegdata")
        add_message(self.con, 1, 1, None, ns(1782475200), 1,
                    cache_has_attachments=1)
        self.add_attachment(1, 1, str(local))
        uploads = []
        s3 = {"bucket": "test-bucket",
              "uploader": lambda p, b, k: uploads.append((p, b, k)) or True}
        sync(self.db_path, self.out, self.state, s3=s3)
        self.assertEqual(
            uploads,
            [(str(local), "test-bucket", "conversations/+15551234567/attachments/1-IMG_001.jpeg")],
        )
        self.assertIn(
            "[attachment: image/jpeg IMG_001.jpeg"
            " s3://test-bucket/conversations/+15551234567/attachments/1-IMG_001.jpeg]",
            self.read_md("+15551234567"),
        )

    def test_heic_photo_is_uploaded_as_jpeg_when_a_converter_is_configured(self):
        local = self.root / "IMG_002.HEIC"
        local.write_bytes(b"heicdata")
        add_message(self.con, 1, 1, None, ns(1782475200), 1,
                    cache_has_attachments=1)
        self.con.execute(
            "INSERT INTO attachment VALUES (1, 'image/heic', 'IMG_002.HEIC', ?)", (str(local),))
        self.con.execute("INSERT INTO message_attachment_join VALUES (1, 1)")
        self.con.commit()
        uploads, convert_dir = [], self.root / "converted"

        def upload(path, bucket, key):
            uploads.append((Path(path).read_bytes(), key))
            return True

        s3 = {"bucket": "test-bucket", "uploader": upload,
              "converter": jpeg_converter, "convert_dir": convert_dir}
        sync(self.db_path, self.out, self.state, s3=s3)
        key = "conversations/+15551234567/attachments/1-IMG_002.jpg"
        self.assertEqual(uploads, [(b"jpeg from heicdata", key)])
        self.assertIn(f"[attachment: image/jpeg IMG_002.jpg s3://test-bucket/{key}]",
                      self.read_md("+15551234567"))
        # The converted copy is removed once uploaded.
        self.assertEqual([p for p in convert_dir.rglob("*") if p.is_file()], [])

    def add_heic_attachment(self, rowid, msg_rowid, name="IMG_002.HEIC"):
        local = self.root / name
        local.write_bytes(b"heicdata")
        self.con.execute(
            "INSERT INTO attachment VALUES (?, 'image/heic', ?, ?)",
            (rowid, name, str(local)),
        )
        self.con.execute(
            "INSERT INTO message_attachment_join VALUES (?, ?)", (msg_rowid, rowid)
        )
        self.con.commit()
        return local

    def _queue_converted_upload(self, convert_dir):
        """Export once with a failing uploader; return the queued JPEG copy."""
        add_message(self.con, 1, 1, None, ns(1782475200), 1,
                    cache_has_attachments=1)
        self.add_heic_attachment(1, 1)
        s3 = {"bucket": "test-bucket", "uploader": lambda p, b, k: False,
              "converter": jpeg_converter, "convert_dir": convert_dir}
        sync(self.db_path, self.out, self.state, s3=s3)
        queued, = json.loads(self.state.read_text())["pending_uploads"]
        self.assertTrue(Path(queued["path"]).exists())
        return s3, queued

    def test_queued_converted_copy_survives_another_bundle_sharing_the_cache(self):
        convert_dir = self.root / "converted"
        s3, queued = self._queue_converted_upload(convert_dir)

        other = self.root / "other bundle"
        s3["uploader"] = lambda p, b, k: True
        sync(self.db_path, other, other / ".sync_state.json", s3=s3)
        self.assertTrue(Path(queued["path"]).exists())

        uploads = []
        s3["uploader"] = lambda p, b, k: uploads.append(Path(p).read_bytes()) or True
        sync(self.db_path, self.out, self.state, s3=s3)
        self.assertEqual(uploads, [b"jpeg from heicdata"])
        self.assertEqual(json.loads(self.state.read_text())["pending_uploads"], [])
        self.assertFalse(Path(queued["path"]).exists())

    def test_queued_converted_copy_is_removed_when_conversion_is_unavailable(self):
        convert_dir = self.root / "converted"
        s3, queued = self._queue_converted_upload(convert_dir)

        # `sips` has gone missing by the time the retry runs.
        uploads = []
        del s3["converter"]
        s3["uploader"] = lambda p, b, k: uploads.append(k) or True
        sync(self.db_path, self.out, self.state, s3=s3)
        self.assertEqual(uploads, [queued["key"]])
        self.assertFalse(Path(queued["path"]).exists())

    def test_heic_photo_is_uploaded_unchanged_when_conversion_fails_or_is_off(self):
        for row, s3_extra in ((1, {}), (2, {"converter": lambda src, dest: False,
                                             "convert_dir": self.root / "converted"})):
            local = self.root / f"IMG_00{row}.heic"
            local.write_bytes(b"heicdata")
            add_message(self.con, row, 1, None, ns(1782475200 + row), 1,
                        cache_has_attachments=1)
            self.con.execute(
                "INSERT INTO attachment VALUES (?, 'image/heic', ?, ?)",
                (row, local.name, str(local)))
            self.con.execute("INSERT INTO message_attachment_join VALUES (?, ?)", (row, row))
            self.con.commit()
            uploads = []
            s3 = {"bucket": "test-bucket",
                  "uploader": lambda p, b, k: uploads.append((p, k)) or True, **s3_extra}
            sync(self.db_path, self.out, self.state, s3=s3)
            key = f"conversations/+15551234567/attachments/{row}-IMG_00{row}.heic"
            self.assertEqual(uploads, [(str(local), key)])
            self.assertIn(f"[attachment: image/heic IMG_00{row}.heic s3://test-bucket/{key}]",
                          self.read_md("+15551234567"))

    def test_failed_upload_retried_next_sync(self):
        local = self.root / "IMG_001.jpeg"
        local.write_bytes(b"jpegdata")
        add_message(self.con, 1, 1, None, ns(1782475200), 1,
                    cache_has_attachments=1)
        self.add_attachment(1, 1, str(local))
        s3 = {"bucket": "test-bucket", "uploader": lambda p, b, k: False}
        sync(self.db_path, self.out, self.state, s3=s3)
        state = json.loads(self.state.read_text())
        self.assertEqual(len(state["pending_uploads"]), 1)
        # reference is written anyway — the key is deterministic
        self.assertIn("s3://test-bucket/conversations/+15551234567/attachments/1-", self.read_md("+15551234567"))
        ok = []
        s3["uploader"] = lambda p, b, k: ok.append(k) or True
        sync(self.db_path, self.out, self.state, s3=s3)
        self.assertEqual(ok, ["conversations/+15551234567/attachments/1-IMG_001.jpeg"])
        state = json.loads(self.state.read_text())
        self.assertEqual(state["pending_uploads"], [])

    def test_missing_attachment_file_noted_without_s3(self):
        # documented limitation: locally-deleted attachments can't be uploaded
        add_message(self.con, 1, 1, None, ns(1782475200), 1,
                    cache_has_attachments=1)
        self.add_attachment(1, 1, str(self.root / "gone.jpeg"), name="gone.jpeg")
        s3 = {"bucket": "test-bucket", "uploader": lambda p, b, k: True}
        sync(self.db_path, self.out, self.state, s3=s3)
        md = self.read_md("+15551234567")
        self.assertIn("[attachment: image/jpeg gone.jpeg]", md)
        self.assertNotIn("s3://", md)
        state = json.loads(self.state.read_text())
        self.assertEqual(state.get("pending_uploads", []), [])

    def test_backfill_plan_maps_attachments_to_conversation_keys(self):
        local = self.root / "IMG_001.jpeg"
        local.write_bytes(b"x")
        add_message(self.con, 1, 1, "hi", ns(1782475200), 0,
                    cache_has_attachments=1)
        self.add_attachment(1, 1, str(local))
        sync(self.db_path, self.out, self.state)  # builds the index
        index = json.loads((self.out / "conversations" / "index.json").read_text())
        plan = build_backfill_plan(self.db_path, index)
        self.assertEqual(
            plan,
            [(str(local),
              "conversations/+15551234567/attachments/1-IMG_001.jpeg")],
        )

    def test_build_link_tree_stages_plan_as_symlinks(self):
        local = self.root / "IMG_001.jpeg"
        local.write_bytes(b"x")
        staging = self.root / "staging"
        plan = [
            (str(local),
             "conversations/+15551234567/attachments/1-IMG_001.jpeg"),
            (str(self.root / "gone.jpeg"),
             "conversations/+15551234567/attachments/2-gone.jpeg"),
        ]
        staged = build_link_tree(plan, staging)
        self.assertEqual(staged, 1)  # missing local files are skipped
        link = staging / "+15551234567" / "attachments" / "1-IMG_001.jpeg"
        self.assertTrue(link.is_symlink())
        self.assertEqual(link.resolve(), local.resolve())
        # re-staging is idempotent
        self.assertEqual(build_link_tree(plan, staging), 1)

    def test_tapbacks_skipped(self):
        # documented limitation: reactions (Loved/Liked/etc.) are not synced
        add_message(
            self.con, 1, 1, "Loved “hey”", ns(1782475200), 1,
            associated_message_type=2000,
        )
        result = sync(self.db_path, self.out, self.state)
        self.assertEqual(result["messages"], 0)

    def test_empty_message_skipped(self):
        # no text, no decodable body, no attachment -> nothing to write
        add_message(self.con, 1, 1, None, ns(1782475200), 0)
        result = sync(self.db_path, self.out, self.state)
        self.assertEqual(result["messages"], 0)
        # but state still advances so we don't rescan it forever
        state = json.loads(self.state.read_text())
        self.assertEqual(state["last_rowid"], 1)

    def test_newest_entry_tracks_the_last_appended_message(self):
        add_message(self.con, 1, 1, "first", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        self.assertEqual(
            self._index()["+15551234567"]["newest_entry"],
            apple_time_to_iso(ns(1782475200)),
        )
        add_message(self.con, 2, 1, "second", ns(1782475300), 1)
        sync(self.db_path, self.out, self.state)
        newest = apple_time_to_iso(ns(1782475300))
        self.assertEqual(self._index()["+15551234567"]["newest_entry"], newest)
        # A run that appends nothing never regresses the cursor.
        sync(self.db_path, self.out, self.state)
        self.assertEqual(self._index()["+15551234567"]["newest_entry"], newest)

    def test_newest_entry_is_not_the_synced_at_value(self):
        add_message(self.con, 1, 1, "first", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        self.assertNotEqual(
            self._index()["+15551234567"]["newest_entry"],
            json.loads(self.state.read_text())["synced_at"],
        )

    def test_unknown_time_never_becomes_the_cursor(self):
        add_message(self.con, 1, 1, "dated", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)
        known = self._index()["+15551234567"]["newest_entry"]
        add_message(self.con, 2, 1, "undated", 0, 0)
        sync(self.db_path, self.out, self.state)
        self.assertIn("unknown-time", self.read_md("+15551234567"))
        self.assertEqual(self._index()["+15551234567"]["newest_entry"], known)

    def test_newest_entry_absent_until_a_message_with_a_timestamp(self):
        add_message(self.con, 1, 1, "undated", 0, 0)
        sync(self.db_path, self.out, self.state)
        self.assertIsNone(self._index()["+15551234567"].get("newest_entry"))

    def test_index_json_written(self):
        add_message(self.con, 1, 2, "yo", ns(1782475200), 0, handle_id=2)
        sync(self.db_path, self.out, self.state)
        index = json.loads((self.out / "conversations" / "index.json").read_text())
        self.assertEqual(index["chat0001"]["title"], "Ski Trip")
        self.assertIn("friend@example.com", index["chat0001"]["participants"])

    def contacts(self):
        return load_contacts(
            [make_contacts_db(str(self.root / "ab.abcddb"))]
        )

    def test_contact_name_becomes_directory(self):
        add_message(self.con, 1, 1, "hey", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state, contacts=self.contacts())
        md = self.read_md("John_Smith")
        self.assertIn("title: 'John Smith'", md)
        self.assertIn("chat_identifier: '+15551234567'", md)
        self.assertFalse((self.out / "conversations" / "+15551234567").exists())

    def test_existing_directory_migrates_to_contact_name(self):
        add_message(self.con, 1, 1, "first", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state)  # no contacts: raw handle dir
        self.assertTrue((self.out / "conversations" / "+15551234567").exists())
        add_message(self.con, 2, 1, "second", ns(1782475300), 1)
        sync(self.db_path, self.out, self.state, contacts=self.contacts())
        md = self.read_md("John_Smith")
        self.assertIn("first", md)
        self.assertIn("second", md)
        self.assertFalse((self.out / "conversations" / "+15551234567").exists())
        index = json.loads((self.out / "conversations" / "index.json").read_text())
        self.assertEqual(index["+15551234567"]["dir"], "John_Smith")

    def test_unnamed_group_titled_by_member_names(self):
        self.con.execute(
            "INSERT INTO chat VALUES (3, 'iMessage;+;chat0002', 'chat0002', NULL, 'iMessage')"
        )
        self.con.execute("INSERT INTO chat_handle_join VALUES (3, 1)")
        self.con.execute("INSERT INTO chat_handle_join VALUES (3, 2)")
        add_message(self.con, 1, 3, "yo", ns(1782475200), 0, handle_id=2)
        sync(self.db_path, self.out, self.state, contacts=self.contacts())
        md = self.read_md("chat0002")  # group dirs keep their stable id
        self.assertIn("title: 'Acme Corp, John Smith'", md)

    def test_symbol_only_contact_name_keeps_identifier_dir(self):
        # a contact saved as just an emoji slugifies to underscores;
        # the directory must stay the stable handle, the title keeps the emoji
        db = str(self.root / "ab2.abcddb")
        con = sqlite3.connect(db)
        con.executescript(
            "CREATE TABLE ZABCDRECORD (Z_PK INTEGER PRIMARY KEY,"
            " ZFIRSTNAME TEXT, ZLASTNAME TEXT, ZORGANIZATION TEXT);"
            "CREATE TABLE ZABCDPHONENUMBER (Z_PK INTEGER PRIMARY KEY,"
            " ZOWNER INTEGER, ZFULLNUMBER TEXT);"
            "CREATE TABLE ZABCDEMAILADDRESS (Z_PK INTEGER PRIMARY KEY,"
            " ZOWNER INTEGER, ZADDRESS TEXT);"
        )
        con.execute("INSERT INTO ZABCDRECORD VALUES (1, '📫', NULL, NULL)")
        con.execute(
            "INSERT INTO ZABCDPHONENUMBER VALUES (1, 1, '+15551234567')"
        )
        con.commit()
        con.close()
        add_message(self.con, 1, 1, "hi", ns(1782475200), 0)
        sync(self.db_path, self.out, self.state, contacts=load_contacts([db]))
        md = self.read_md("+15551234567")
        self.assertIn("title: '📫'", md)

    def test_okf_index_md_written(self):
        add_message(self.con, 1, 2, "yo", ns(1782475200), 0, handle_id=2)
        sync(self.db_path, self.out, self.state)
        root = (self.out / "index.md").read_text()
        self.assertIn("okf_version: '0.2'", root)
        conv = (self.out / "conversations" / "index.md").read_text()
        self.assertIn("Ski Trip", conv)
        self.assertIn("chat0001/messages.md", conv)


class TestDrainUploads(unittest.TestCase):
    """drain_uploads is the shared queue drainer: parallel, bounded, and it
    never loses an item it did not confirm."""

    def test_uploads_run_concurrently(self):
        # A serial drainer cannot finish 8 blocking uploads inside one barrier
        # wait; a parallel one releases the barrier and returns.
        import threading
        barrier = threading.Barrier(8, timeout=10)
        items = [{"path": f"/tmp/f{i}", "key": f"k{i}"} for i in range(8)]

        def upload(path, bucket, key):
            barrier.wait()
            return True

        self.assertEqual(
            drain_uploads(items, "b", upload, exists=lambda p: True, workers=8), [])

    def test_failures_are_kept_and_successes_dropped(self):
        items = [{"path": f"/tmp/f{i}", "key": f"k{i}"} for i in range(4)]
        still = drain_uploads(
            items, "b", lambda p, b, k: k in ("k1", "k3"),
            exists=lambda p: True, workers=4)
        self.assertEqual([i["key"] for i in still], ["k0", "k2"])

    def test_vanished_files_are_dropped_without_uploading(self):
        items = [{"path": "/tmp/gone", "key": "k0"}]
        calls = []
        still = drain_uploads(
            items, "b", lambda p, b, k: calls.append(k) or True,
            exists=lambda p: False, workers=2)
        self.assertEqual((calls, still), ([], []))

    def test_deadline_stops_early_and_requeues_the_rest(self):
        # Past deadline: nothing is attempted and the whole queue survives, so a
        # cron run that is out of time cannot drop work.
        items = [{"path": f"/tmp/f{i}", "key": f"k{i}"} for i in range(5)]
        calls = []
        still = drain_uploads(
            items, "b", lambda p, b, k: calls.append(k) or True,
            exists=lambda p: True, workers=2, deadline=0.0)
        self.assertEqual(calls, [])
        self.assertEqual(len(still), 5)

    def test_raising_uploader_keeps_the_item_queued(self):
        # A raising uploader must not propagate: drain_uploads runs before the
        # caller saves last_rowid, so an escaping exception would lose the cursor
        # and the next run would append duplicate messages.
        items = [{"path": "/tmp/f0", "key": "k0"}, {"path": "/tmp/f1", "key": "k1"}]

        def boom(path, bucket, key):
            if key == "k0":
                raise OSError("connection reset")
            return True

        still = drain_uploads(items, "b", boom, exists=lambda p: True, workers=2)
        self.assertEqual([i["key"] for i in still], ["k0"])

    def test_non_bool_uploader_result_is_coerced(self):
        still = drain_uploads([{"path": "/tmp/f0", "key": "k0"}], "b",
                              lambda p, b, k: None,
                              exists=lambda p: True, workers=1)
        self.assertEqual([i["key"] for i in still], ["k0"])

    def test_deadline_is_passed_to_the_uploader_when_it_accepts_one(self):
        # A per-file timeout longer than the whole budget would let one slow
        # file overrun the run, so the drain offers its deadline to uploaders
        # that can use it.
        seen = {}

        def upload(path, bucket, key, deadline=None):
            seen["deadline"] = deadline
            return True

        future = time.monotonic() + 60
        drain_uploads([{"path": "/tmp/f0", "key": "k0"}], "b", upload,
                      exists=lambda p: True, workers=1, deadline=future)
        self.assertEqual(seen["deadline"], future)

    def test_uploader_without_deadline_parameter_still_works(self):
        calls = []
        still = drain_uploads([{"path": "/tmp/f0", "key": "k0"}], "b",
                              lambda p, b, k: calls.append(k) or True,
                              exists=lambda p: True, workers=1, deadline=None)
        self.assertEqual((calls, still), (["k0"], []))

    def test_order_is_preserved_for_requeued_items(self):
        items = [{"path": f"/tmp/f{i}", "key": f"k{i}"} for i in range(6)]
        still = drain_uploads(items, "b", lambda p, b, k: False,
                              exists=lambda p: True, workers=4)
        self.assertEqual([i["key"] for i in still], [f"k{i}" for i in range(6)])


class TestCollapsedUploadFailures(unittest.TestCase):
    """#1431 — a hot error loop (every attachment denied the same way, every
    run) once wrote 426k identical lines into a 112 MB sync log. One line per
    distinct cause, with a count; a second, different problem stays visible."""

    def drain(self, items, uploader):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            drain_uploads(items, "b", uploader, exists=lambda p: True, workers=1)
        return [line for line in stderr.getvalue().splitlines() if line]

    def items(self, count):
        return [{"path": f"/tmp/f{i}", "key": f"k{i}"} for i in range(count)]

    def test_one_line_with_a_count_for_repeats_of_one_cause(self):
        def boom(path, bucket, key):
            raise OSError("Operation not permitted")

        lines = self.drain(self.items(50), boom)
        self.assertEqual(len(lines), 1, lines)
        self.assertIn("50", lines[0])
        self.assertIn("Operation not permitted", lines[0])
        self.assertIn("k0", lines[0], "the first key is named so the cause can be traced")

    def test_distinct_causes_each_get_their_own_line(self):
        def boom(path, bucket, key):
            raise OSError(f"cause-{key}")

        lines = self.drain(self.items(50), boom)
        self.assertEqual(len(lines), 50, lines)

    def test_a_second_different_cause_is_not_hidden_by_the_majority(self):
        def boom(path, bucket, key):
            raise OSError("bucket is gone" if key == "k7" else "Operation not permitted")

        lines = self.drain(self.items(50), boom)
        self.assertEqual(len(lines), 2, lines)
        self.assertTrue(any("bucket is gone" in line for line in lines))

    def test_a_run_without_failures_writes_nothing(self):
        self.assertEqual(self.drain(self.items(50), lambda p, b, k: True), [])

    def test_an_uploader_that_reports_its_own_cause_is_collapsed_too(self):
        # The 426k-line spam came from the uploader's own non-zero-exit line,
        # not from a raised exception: it reports through the drain instead.
        def upload(path, bucket, key, report=None):
            report("exit 1: no Full Disk Access")
            return False

        lines = self.drain(self.items(50), upload)
        self.assertEqual(len(lines), 1, lines)
        self.assertIn("50", lines[0])

    def test_a_silent_false_result_is_requeued_without_a_line(self):
        # No cause to report: the drain does not invent one.
        self.assertEqual(self.drain(self.items(3), lambda p, b, k: False), [])


class TestUploadableFilter(unittest.TestCase):
    """Link-preview payloads are metadata, not media worth storing."""

    def test_plugin_payloads_are_not_uploadable(self):
        self.assertFalse(is_uploadable("/x/Y.pluginPayloadAttachment"))
        self.assertFalse(is_uploadable("/x/Y.PLUGINPAYLOADATTACHMENT"))

    def test_real_media_is_uploadable(self):
        for name in ("a.jpeg", "b.HEIC", "c.mov", "d.pdf", "e.png"):
            self.assertTrue(is_uploadable("/x/" + name), name)


class TestSourceStaleness(unittest.TestCase):
    """A frozen source database must be visible in the job's own output.

    Notes.app went unopened for ~8 weeks and WhatsApp for ~2; both stores
    stopped advancing and the exporters reported "0 changed" every two minutes
    with no error, so nobody could tell a healthy sync from a dead source.
    """

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.db = Path(self.tmp.name) / "source.sqlite"
        self.db.write_text("x")

    def test_a_fresh_source_reports_no_staleness(self):
        self.assertIsNone(source_staleness(str(self.db)))

    def test_a_cold_source_reports_its_age(self):
        import os
        when = time.time() - 9 * 86400
        os.utime(self.db, (when, when))
        age = source_staleness(str(self.db))
        self.assertIsNotNone(age)
        self.assertGreater(age, 8 * 86400)

    def test_the_threshold_is_respected(self):
        import os
        when = time.time() - 2 * 3600
        os.utime(self.db, (when, when))
        self.assertIsNone(source_staleness(str(self.db), threshold=6 * 3600))
        self.assertIsNotNone(source_staleness(str(self.db), threshold=3600))

    def test_a_missing_source_is_not_reported_as_stale(self):
        # Absence is a different failure with a different message; this helper
        # must not claim a missing file is merely old.
        self.assertIsNone(source_staleness(str(self.db) + ".nope"))

if __name__ == "__main__":
    unittest.main()
