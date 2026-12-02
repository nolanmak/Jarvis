# iMessage history sync and replies

The exporter, sender and scheduler ship in `scripts/imessage/`. You need one
source repository; message data lives in a private directory outside it. A Mac
with Messages synced to your account exports history. The agent can read that
directory locally or receive it over SSH on Linux. With sending enabled, the
agent drafts replies as approval cards and a sender on the Mac delivers the
ones you approve; see [Sending replies](#sending-replies).

## On the Mac

Use Python 3.9 or newer. The exporter uses Python's standard library. Run commands
from this checkout; you do not need to build or run the agent on the exporting Mac.

1. Open Messages and let your history finish downloading.
2. In System Settings → Privacy & Security → Full Disk Access, grant access to
   your terminal for the initial export. The scheduled Python executable also
   needs access; find its path with `python3 -c 'import sys; print(sys.executable)'`.
   macOS controls access to Messages data through [Full Disk Access](https://support.apple.com/en-mide/guide/mac-help/mchl211c911f/mac).
3. Export once:

   ```sh
   python3 scripts/imessage/sync.py
   ```

The default output is `$HOME/.local/share/augmentagent/imessage-bundle`.
`--out /absolute/private/path` selects another directory. Output inside this
checkout or any Git repository is rejected. The database is opened read-only;
messages and cursor state are written with private permissions. Contact names
are resolved when readable; `--no-contacts` skips that lookup.

## Connect the agent

For a local agent, set this in its `.env`, using your actual absolute path:

```dotenv
AUGMENTAGENT_IMESSAGE_REPO_DIR=/absolute/path/to/private/imessage-bundle
```

The variable keeps its historical name, but the directory does not need Git.
Restart the daemon after setting it. It imports on startup and every 30 minutes.
LLM knowledge capture of new messages is off by default; enable it with
`AUGMENTAGENT_HISTORY_WIKI_CAPTURE=1`.
For person-page backfill, preview and then apply:

```sh
./target/release/augmentagent --wiki-dir /absolute/path/to/wiki imessage sync
./target/release/augmentagent --wiki-dir /absolute/path/to/wiki imessage sync --apply
```

### Linux agent / separate host

Install `rsync` on both hosts and configure SSH key authentication from the Mac
to the agent host. Connect interactively once to verify its host key. On the
agent host, create a dedicated directory owned by the agent user:

```sh
mkdir -p "$HOME/.local/share/augmentagent/imessage-bundle"
chmod 700 "$HOME/.local/share/augmentagent/imessage-bundle"
```

On the Mac, export and mirror to that directory (replace the example destination):

```sh
python3 scripts/imessage/sync.py --remote agent@agent-host:/home/agent/.local/share/augmentagent/imessage-bundle
```

Set `AUGMENTAGENT_IMESSAGE_REPO_DIR` on the receiving agent to that host's absolute
directory, then restart its daemon. The remote directory must already exist and
must be outside the agent's source checkout. Remote paths support letters,
numbers, underscores, dots, slashes and hyphens. Transfers use SSH in batch mode;
the scheduled job must be able to use the key without a password prompt.
Only conversation files and the bundle index are mirrored, without deleting
remote files. The local export cursor and attachment source paths stay on the Mac.
Failed transfers retry on the next run even if there are no new messages.

## Schedule every 30 minutes

After the manual export succeeds, install the Mac job:

```sh
python3 scripts/imessage/schedule.py
# For a separate agent host, pass the same exporter options after --:
python3 scripts/imessage/schedule.py -- --remote agent@agent-host:/home/agent/.local/share/augmentagent/imessage-bundle
```

Choose the command matching your deployment. Include `--out` or other exporter
options again if used for the manual export. Rerunning replaces only this job.
It uses macOS launchd with `RunAtLoad` and `StartInterval`, running immediately,
at login and at 30-minute intervals while awake; see Apple's
[launchd plist reference](https://github.com/apple-oss-distributions/launchd/blob/main/man/launchd.plist.5).
The Mac must be logged in and awake to export; the agent's separate polling
interval means a message may take another 30 minutes to appear after export.

Use `--interval 15` before `--` to change the export interval. The installer prints
the Python path requiring Full Disk Access and the log location. Inspect failures:

```sh
launchctl print "gui/$(id -u)/org.augmentagent.imessage-sync"
tail -n 30 "$HOME/Library/Logs/augmentagent/imessage-sync.log"
```

After granting disk access, trigger a retry with
`launchctl kickstart "gui/$(id -u)/org.augmentagent.imessage-sync"`.
If you move the checkout or Python installation, rerun the installer.
Uninstall with `python3 scripts/imessage/schedule.py --uninstall`; data is retained.

## Attachments and limitations

Attachment metadata is exported by default. Uploading attachment files requires
the AWS CLI and explicit `--s3-bucket YOUR_PRIVATE_BUCKET`, optionally with
`--aws-profile YOUR_PROFILE`. Use your own private bucket and credentials outside
the repo. Attachments already exported without S3 are not retroactively uploaded
by this command; `backfill.py` covers earlier history.

HEIC and HEIF photos (the iPhone default) are uploaded as JPEG copies, because
the drafting models cannot open HEIC. The conversion uses macOS `sips`; if it
fails, the original file is uploaded unchanged. Photos uploaded before this
was added stay HEIC. Jarvis converts those older objects to a temporary,
readable JPEG when it fetches them for chat or drafting. On Linux, make
`heif-convert` (provided by Ubuntu's `libheif-examples` package) available on
the Jarvis service's PATH. On macOS, Jarvis uses the built-in `sips`.

### Setting up the bucket

Attachment upload is opt-in and needs a private bucket plus credentials that can
write to it. Nothing about this is read from the repo.

1. Create a bucket in your own AWS account. Keep it private — block all public
   access, and prefer default encryption. The exporter never changes bucket
   settings and never makes an object public.
2. Create an IAM user or role whose policy allows `s3:PutObject` on
   `arn:aws:s3:::YOUR_BUCKET/*`. Nothing more is required to export; add
   `s3:ListBucket` on `arn:aws:s3:::YOUR_BUCKET` only if you want to audit what
   landed there.
3. Store its credentials in a named AWS profile outside this checkout:

   ```sh
   aws configure --profile YOUR_PROFILE
   ```

4. Verify the credentials resolve before scheduling anything:

   ```sh
   aws sts get-caller-identity --profile YOUR_PROFILE
   ```

5. Export with upload enabled:

   ```sh
   python3 scripts/imessage/sync.py --s3-bucket YOUR_BUCKET --aws-profile YOUR_PROFILE
   ```

Pass the same two options after `--` when installing the schedule, or attachments
export as metadata only. A scheduled job runs without your shell profile, so the
credentials must live in the AWS profile itself and not in environment variables
set by your shell.

### How the upload queue behaves

Every attachment is queued in `.sync_state.json` under `pending_uploads` and
uploaded by a bounded parallel drain — `UPLOAD_WORKERS` files at a time, for at
most `UPLOAD_BUDGET_S` seconds per run. The reference in `messages.md` is written
either way, because the S3 key is deterministic and does not depend on the upload
succeeding.

An item leaves the queue only when it uploaded or its local file is gone.
Anything the run did not attempt stays queued for the next one, so a run that
runs out of time costs progress, never data. Upload failures print the key and
the AWS error to stderr, which the scheduled job writes to its log — check there
first if the queue stops shrinking.

Link previews (`.pluginPayloadAttachment`) are skipped: they are rich-URL card
payloads, not media. They are listed in `SKIP_ATTACHMENT_SUFFIXES`.

Size the interval so a run can finish. A serial upload of a large backlog cannot
complete inside a short interval — each `aws s3 cp` pays a process start, so
hundreds of queued files take far longer than a two-minute tick. If you are
importing years of history, run the first export by hand to completion before
scheduling it, and check the queue afterwards:

```sh
python3 -c "import json;print(len(json.load(open('.sync_state.json'))['pending_uploads']))"
```

The exporter was ported from the existing bundle job and retains its incremental
ROWID cursor and conversation format. It skips tapbacks; attributed-body decoding
is best effort. It imports locally available history and does not propagate edits
or deletions. Keep the output and `.sync_state.json` together; deleting just the
cursor can duplicate history. Do not point two exporters at the same bundle.

## Existing installations and open-source boundaries

Existing cron jobs, private bundle repositories, configuration and data do not
change by adding this code. The daemon still pulls existing Git bundles. New
plain directories bypass Git. The new installer manages only
`org.augmentagent.imessage-sync`; it does not alter any existing crontab.

To migrate later, stop the old exporter first, create a separate private output
directory, run this exporter and point the agent at the new directory. Keep the
old bundle until verification is complete. Do not run both jobs against one
output or copy a private bundle into this source repository.

Only reusable code and synthetic tests belong in the public repo. Messages,
contacts, state, logs, bucket settings and SSH/AWS credentials are private runtime
data. The new exporter never stages, commits or pushes Git files. Ingested history
may be sent to the agent's configured model provider for knowledge capture.

## Sending replies

Replies work like other channels: a new message in an opted-in conversation
becomes an approval card with a draft, and nothing is sent until you approve
it. Approve does not touch Messages. It queues the reply in the agent's
outbox; a sender job on the Mac claims it, sends it with AppleScript and reads
`chat.db` to confirm what happened, then reports back. The action turns
`sent`, or `error` with the reason, and failures are posted as flag notices.

```
agent (macOS or Linux)                    Mac signed in to Messages
new message -> draft -> card
approve -> outbox row
                            <- claim ---  send.py (launchd)
                                          osascript, then verify in chat.db
                            <- complete -
action sent / error
```

The Mac always calls the agent: directly when both run on the same Mac, or
over SSH to a Linux agent. The agent host holds no credentials for the Mac.

### Enable it on the agent

```dotenv
AUGMENTAGENT_IMESSAGE_REPO_DIR=/absolute/path/to/private/imessage-bundle
AUGMENTAGENT_IMESSAGE_SEND_ENABLED=1
# SMS relay is separately opt-in; it is off by default.
AUGMENTAGENT_IMESSAGE_SMS_SEND_ENABLED=1
# Optional: poll the bundle more often than every 30 minutes.
AUGMENTAGENT_IMESSAGE_POLL_SECS=120
```

`AUGMENTAGENT_IMESSAGE_SEND_ENABLED` is the kill-switch. While it is unset or
`0`, Approve refuses and the outbox hands nothing to the Mac. Restart the
daemon after changing it. Existing one-to-one SMS conversations can create approval
cards, but their approved rows remain queued until
`AUGMENTAGENT_IMESSAGE_SMS_SEND_ENABLED=1` is also set. RCS remains
unsupported; compose is limited to one-to-one conversations.

Conversations are opt-in in both directions. Use the conversation identifier
from the bundle index: a phone number or Apple ID email for a 1:1 chat.

```sh
augmentagent imessage allow-inbound  +15555550100  # draft cards for new messages
augmentagent imessage allow-outbound +15555550100  # allow approved replies to send
augmentagent imessage allowlist                    # show both lists
augmentagent imessage deny-outbound  +15555550100
```

Cards are approved from Discord as usual. From a terminal on the agent host:
`augmentagent imessage approve <action_id>` or `augmentagent imessage skip
<action_id>`, with the same checks. `augmentagent imessage outbox list` shows
queued and finished sends without bodies or recipients.

### Install the sender on the Mac

The sender needs two macOS permissions, and which program they attach to
depends on how the job is started:

| Started by | Full Disk Access (read `chat.db`) | Automation (control Messages) |
|---|---|---|
| launchd (`schedule.py --job send`) | the Python the installer prints | `osascript`, prompted on first send |
| cron | `cron` | `cron` → Messages, in System Settings › Privacy & Security › Automation |

A missing Full Disk Access grant makes the sender stop before claiming
anything, with a message naming Full Disk Access. A missing Automation grant
shows up as `osascript timed out` on the reply's error, because macOS cannot
show the permission prompt to a background job; the reply is marked failed,
not retried. Run the first send by hand from a terminal to accept prompts,
and check both grants before relying on the schedule.

For an agent on the same Mac:

```sh
python3 scripts/imessage/send.py --agent-dir /absolute/path/to/agent/checkout
python3 scripts/imessage/schedule.py --job send -- --agent-dir /absolute/path/to/agent/checkout
```

For a Linux agent, use the same SSH setup as the exporter (key-based, batch
mode, host key already accepted) and pass the agent's checkout path on that
host:

```sh
python3 scripts/imessage/send.py --remote agent@agent-host --agent-dir /home/agent/Jarvis
python3 scripts/imessage/schedule.py --job send -- --remote agent@agent-host --agent-dir /home/agent/Jarvis
```

The send job runs every 15 seconds (`--every-seconds` changes it) and reuses
one SSH connection for two minutes. Logs go to
`~/Library/Logs/augmentagent/imessage-send.log`. Uninstall with
`python3 scripts/imessage/schedule.py --job send --uninstall`.

### Keeping the Mac checkout current

The Mac jobs run straight from this checkout, and the Linux auto-updater never
touches it. Install the updater so fixes merged to `main` reach the Mac:

```sh
python3 scripts/imessage/schedule.py --job update --interval 5
```

Every 5 minutes it fast-forwards the checkout to `origin/main`. It never
rebases, resets or discards work. A checkout that is off `main`, has edits to
tracked files, or has diverged is left alone, and the reason is logged. When
`scripts/imessage` changes it restarts the long-running owner-capture job; the
send job picks up new code on its next 15-second run. Each run's result and
commit are written to `~/.local/state/augmentagent/mac-update/mac-update.json`,
and the log is `~/Library/Logs/augmentagent/mac-update.log`.

End-to-end latency is the exporter interval plus the agent poll interval for
the card, then the send interval once you approve.

### Delivery guarantees

- `osascript` exits 0 even when delivery fails, so the sender only trusts
  `chat.db`: a sent reply has an outgoing row in the target chat with
  `is_sent = 1` and `error = 0`. Undeliverable sends show `error = 22`.
- At most once. The sender journals each item before sending. If it dies
  mid-send, the next run decides the outcome from `chat.db` and never sends
  that item again. A claim nobody reports within 10 minutes
  (`AUGMENTAGENT_IMESSAGE_CLAIM_TIMEOUT_SECS`) is marked unknown, and you
  are told to check Messages before resending.
- A reply the Mac has not picked up within an hour
  (`AUGMENTAGENT_IMESSAGE_OUTBOX_MAX_AGE_SECS`) expires instead of going
  out late.
- The agent's own sends come back through the exporter and are recognised,
  so they do not create cards. A reply you type yourself retires the
  pending card for that conversation.

### Limits

- iMessage conversations, text only. SMS and RCS conversations are refused
  unless phone-service support is on (see below); SMS dispatch also needs its
  separate send opt-in. Group chats need a `chat_guid` in the bundle index (written by
  this exporter, not by older jobs) and their own `allow-outbound` entry;
  a group without a `chat_guid` still gets a card, but Approve is refused.
  Compose is 1:1 only.

### SMS and RCS conversations (#2283)

Threads with people who do not use iMessage (Android phones) are SMS or RCS.
The Mac sends them through the paired iPhone, so this needs:

1. On the iPhone: Settings > Apps > Messages > Text Message Forwarding, with
   the Mac that runs the sender turned on.
2. On the agent: `AUGMENTAGENT_IMESSAGE_SMS_ENABLED=1`.
3. For SMS dispatch: `AUGMENTAGENT_IMESSAGE_SMS_SEND_ENABLED=1`.

While either of the first two is missing, SMS/RCS threads get no reply cards, and compose and
Approve refuse them with a message naming both steps. With the first two in place, SMS/RCS threads work like iMessage threads:
the same allowlists, owner approval and at-most-once outbox. SMS remains
pending until its separate dispatch opt-in is enabled. The card names the service ("SMS (Android): <name>" on
a reply card, "New message · SMS (Android)" on a compose card) so you see it
before approving, and the sender uses that service's account in Messages.
Which service a thread uses follows its latest message, so a thread that
moved to iMessage is sent as iMessage.

### Group chats (#1738)

Groups get reply cards like a 1:1 conversation, with a higher bar. They
follow the same owner defaults as 1:1 chats (`contact-defaults`), so with
inbound defaults on, every group drafts with no per-group step; without
defaults, `allow-inbound <chat identifier>` opts one group in. Triage drafts only when the
newest message addresses you (by name, a direct question, or an answer to
something you said) or asks something that is clearly yours to answer.
General chatter is ingested and skipped, not flagged. The card's subject is
`iMessage group: <title>` and its To field lists every member. Approve sends
to the group's `chat_guid`, never to a member's handle.

`deny-inbound <chat identifier>` / `deny-outbound <chat identifier>` exclude
one group even while the defaults are on. A member's own allowlist entry or
denial does not apply to the group. The chat identifier is the key in
`conversations/index.json` (a `chat…` id or a 32-character hex id).
Teammate coverage (#1700) applies to group cards: a rostered teammate
answering the asker in the group retires the card.
- The Mac must be logged in and awake, with Messages signed in.
- No attachments, tapbacks, edits or unsend. BlueBubbles and Messages'
  private API are not used; System Integrity Protection stays enabled.

## Composing new messages (#1635)

Replies answer a text that came in. `imessage compose` starts one, the way
`gmail compose --post` and `slack compose` do on their platforms, and it
raises the same approval card: nothing is sent until you approve it, and
Approve queues the text through the same outbox and Mac sender.

```sh
augmentagent --wiki-dir /absolute/path/to/wiki imessage compose --to "Jane" --body "running ten minutes late" --post
augmentagent imessage compose --to +15555550100 --body-file - --post < message.txt
augmentagent --wiki-dir /absolute/path/to/wiki imessage compose --to "Jane" --body "hi"            # preview only
augmentagent imessage compose --to "#Trip planning" --body "running late" --post                     # a group chat
augmentagent imessage compose --chat-guid "any;+;chat123456789" --body "running late" --post          # same, by GUID
augmentagent --wiki-dir /absolute/path/to/wiki imessage compose --to "Jane" --to "Sam" --body "hi both" --post  # the group of exactly Jane and Sam
augmentagent imessage compose --to "imessage:chat123456789" --body "running late" --post              # a group by thread id
```

`--to` takes a person from the wiki (full or first name, or page slug, matched
against the explicit `imessage:` identities on `people/*.md`), an E.164
phone number, an Apple-ID email, or `#<group title>` for an existing iMessage
group chat (`--chat-guid <guid>` picks one of several groups sharing a title).
Repeat `--to` to name a group by its members: it resolves to the one existing
group whose members are exactly those people (in any order); a group's thread
id (`imessage:chat…`) also addresses it (#3174). A new group is never started:
create it in Messages on the Mac first.
The group card lists its members; Approve sends to the group's exported chat
GUID, the same way a group reply does. Resolution fails closed, and every
refusal names what to do:

- a name matching several people lists them and stores nothing;
- a person with no explicit iMessage identity in the wiki is refused;
- the handle must already have a 1:1 `iMessage` conversation in the bundle
  (SMS and RCS are refused; a person you have never texted from the Mac is
  refused with "text them once from the Mac, then re-run");
- a group must match exactly one exported iMessage group with a chat GUID
  (two groups with the same title are listed with their GUIDs; a group with no
  exported GUID, or an SMS/RCS group, is refused);
- the conversation must be on `allow-outbound`, and
  `AUGMENTAGENT_IMESSAGE_SEND_ENABLED=1` must be set.

The owner can opt all existing and future iMessage conversations, groups included, into
incoming reply drafting and outgoing approval cards with:

```sh
augmentagent imessage contact-defaults --inbound true --outbound true
```

This policy persists in the database. Both defaults are off until explicitly
selected by the owner. `deny-inbound <handle>` and `deny-outbound <handle>` are
persistent exceptions, even while the defaults are on; `allow-inbound` and
`allow-outbound` remove the corresponding exception. `imessage allowlist` shows
the defaults and exceptions. Set both flags to `false` to return to explicit
allowlists. Compose remains 1:1 only.
Neither this policy nor composing bypasses Approve or the global send switch.
The agent cannot change this policy from an ask session.

Only after every check passes is one pending card stored. A second compose to
the same person while the first is still pending replaces it. The card is
labelled *New message · iMessage* with a **To** field; Revise redrafts against your
text with no inbound to quote; Approve runs the same checks again and queues
the outbox row; Skip discards it. A text you send by hand retires a pending
*reply* card for that conversation but leaves a pending *compose*, since
nothing has answered it, and adds a note that you texted since composing. The sent text comes back through the exporter and is
recognised as the agent's own, so it never produces a reply card.

With `DISCORD_BOT_TOKEN` and `DISCORD_CHANNEL_ID` in the environment (the
daemon's `.env`), `--post` posts the card immediately; otherwise the pending
row waits for the daemon's approval queue. From Discord or an ask session,
"text Jane that I'm running late" runs this command for you; the agent can
raise the card but cannot approve it, change the allowlists, or send.

## Proactive owner alerts (#1393)

Owner alerts share the existing outbox and Mac sender, but have a separate,
default-off policy. They never create an inbound message or approve a reply.
Only the explicitly configured owner handle can receive these alerts; contact
reply approvals and allowlists retain their existing behavior. Keep the global
`AUGMENTAGENT_IMESSAGE_SEND_ENABLED=1` switch enabled as well.

First verify the destination with the owner and a synthetic test. A self-chat
row does not prove that the owner's iPhone shows a notification. Then enable:

```sh
augmentagent imessage alerts configure --destination +15555550100 --enabled
```

Use the real, verified number in place of the synthetic example. Disable with
`augmentagent imessage alerts configure` (no `--enabled`); claims check this
persisted policy on every dispatch, without a daemon restart. Changing the
destination never redirects already queued texts to the new number.

The durable alert contract contains a stable source-derived ID, source link,
sender, required action, urgency, reason, known deadline and IANA timezone,
optional meeting ID, usefulness expiry, escalation time, and acknowledgment/
resolution state. Duplicate ingestion preserves acknowledgment. Critical alerts
are eligible immediately; high alerts wait until their escalation time and only
text while unacknowledged. Routine items never text. Unknown deadlines are
displayed as unknown, with an explicit usefulness timeout. Discord classification
and controls use this same store contract (#1392).

Synthetic end-to-end example (use a fresh ID for each intentional test):

```sh
augmentagent imessage alerts create owner-alert-test-1 \
  --sender 'Synthetic acceptance test' \
  --action 'Confirm this notification appeared on your iPhone' \
  --reason 'Verify unattended escalation delivery' \
  --source-url https://github.com/nolanmak/Jarvis/issues/1393 \
  --urgency critical --timezone America/New_York --useful-seconds 300
augmentagent imessage alerts status owner-alert-test-1
augmentagent imessage outbox health
```

Do not run `send.py` manually for unattended acceptance. Leave the 15-second
launchd job to claim the row. Record creation and confirmed-send times, verify
the elapsed time is under 60 seconds while healthy, and record the phone-receipt
follow-up below. Check again after reloading the sender job; login and awake
operation remain prerequisites. Test high urgency with
`--urgency high --escalation-seconds 60`, then repeat with acknowledgment
before that threshold. `alerts acknowledge ID` (alias `seen`) is the CLI form of
the **Mark as seen** button: it records that you saw the item, which stays open
with its preparation reminders armed. `alerts resolve ID` (alias `done`) is the
CLI form of **Mark done / stop reminders** and is the only control that ends
them. Neither authorizes any reply. `alerts snooze ID --seconds 600`
rejects crossing the deadline unless `--override-deadline` is explicit.

Phone receipt and notification visibility are a manual owner follow-up, and stay
recorded as **unverified** until the owner reports back. A `sent` status, a
`chat.db` row with `is_sent=1` and `error=0`, and a healthy sender together only
prove the Mac handed the text to Messages. None of them, and no offline test,
prove the iPhone showed a notification. So ask the owner to look at the phone for
the synthetic alert, with that conversation unmuted and Messages notifications
allowed. Until then, write acceptance records as "sent, phone receipt unverified".
This follow-up does not block the transport or the sender rollout, and it never
becomes verified from mocks, heartbeats or send status alone.

Acknowledgment/resolution cancels queued texts at reconciliation or the final
atomic claim. A text already handed to the Mac cannot be recalled. Owner claims
carry a five-second dispatch lease, checked before calling Messages; keep both hosts'
clocks synchronized. Once AppleScript has started, Messages may finish delivery
after an acknowledgment, deadline, or process timeout. A timeout is **unknown**,
not proof of failure. Unknown work is never automatically resent. A repeated
identical completion report is accepted so an SSH response lost after commit
does not trap the sender's crash journal.

Alert text status distinguishes queued, claimed, sent, failed, expired, cancelled,
and unknown. Expiry follows the alert's usefulness/deadline rather than the
generic approved-reply one-hour timeout. Reconnecting the Mac does not resurrect
expired, acknowledged, or already attempted alerts. Countdown text is refreshed
at claim time. `sent` still means `chat.db` evidence, not phone receipt or task
acknowledgment; Discord reminders remain independent of transport success.

The updated sender reports a heartbeat even with an empty queue, and reports a
fixed Full Disk Access diagnostic when it cannot read Messages. No heartbeat for
two minutes is unhealthy; the daemon's one-minute reconciliation tick surfaces
that in Discord (worst case three minutes after the last heartbeat). Failure
notices are capped at one per ten minutes. Health includes the last confirmed
send time. If degraded, inspect `launchctl print`, the sender log, Mac power/sleep,
Messages login, the scheduled Python's Full Disk Access and Automation grants,
and batch SSH from the Mac to Linux over Tailscale. A healthy heartbeat alone
does not prove Automation permission or a successful send.

Deploy the Linux CLI before the updated Python sender, since the latter requires
`outbox heartbeat` and reports `unknown` outcomes. Keep the Mac's journal and
state directory during updates. Never delete a crash journal or requeue an unknown
send as a recovery shortcut; reconcile against `chat.db` first.

## Regression tests

```sh
python3 -m unittest discover -s scripts/imessage/tests -v
./scripts/cargo-managed.sh test -p augmentagent-channel-imessage
./scripts/cargo-managed.sh test -p augmentagent-store --test imessage_outbox --test imessage_compose
./scripts/cargo-managed.sh test -p augmentagent-cli --test imessage_outbox_cli --test imessage_compose_cli
./scripts/cargo-managed.sh test -p augmentagent-cli --bin augmentagent imessage_send
./scripts/cargo-managed.sh test -p augmentagent-cli --bin augmentagent imessage_compose
```

Python tests use synthetic SQLite databases and require neither a Mac nor access
to personal messages. Actual Full Disk Access and launchd behavior must be checked
on the exporting Mac.
