# Conversation view: platform coverage

Epic #3105. Every reply approval card can open the full conversation its
draft answers (`conversation.read`, #3106) before Approve. The view always
returns what Jarvis has stored (ingested messages, plus replies Jarvis sent
on the thread, shown as the owner's). A platform with a **live source** also
reads the conversation from the channel itself, so messages that were never
ingested appear too, the owner's own replies above all. A live failure
(expired sign-in, rate limit, timeout) never hides the stored messages: the
view comes back `partial` with a reason.

Sources register in `crates/augmentagent-cli/src/conversation_sources/`,
keyed by `emails.platform`, and only when the channel's credentials load.

## Reply channels

Audit of every place that creates a reply approval card
(`Store::log_action`, `log_action_with_envelope`, `log_action_code_mode`).
The platform is the `emails.platform` of the card's trigger row.

| `emails.platform` | Card source | Conversation view |
|---|---|---|
| `gmail` | `augmentagent-channel-email` (inbound, scheduled, outbound) | live (#3109) |
| `slack` | `augmentagent-channel-slack` (channel, contact compose) | live (#3112) |
| `discord` | `augmentagent-channel-discord-dm` | live (#3110) |
| `imessage` | `augmentagent-channel-imessage`, `imessage_send` compose | live (#3113) |
| `whatsapp` | `augmentagent-channel-whatsapp`, `whatsapp-history` reply, `whatsapp_compose` | live (#3113) |
| `linkedin` | `augmentagent-channel-linkedin` (DM channel; own-post, friend-feed and invitation cards share the platform) | live: `augmentagent-channel-linkedin` `LinkedInConversationSource` (`ArchiveReader::conversation` + `ArchiveReader::messages`, owner = profile urn). Comment and invitation cards have no DM conversation and fall back to stored. |
| `socialapi` | `augmentagent-channel-socialapi` DMs (Instagram business, Facebook Messenger and any other network it fronts; the network is in the sender tag) and own-post comments | live: `augmentagent-channel-socialapi` `SocialApiConversationSource` (`SocialApiClient::list_messages`, owner = provider-stated `outgoing`). Newest page only; older messages from storage. Own-post comment cards stay stored only (their thread is a post). |
| `instagram` | `augmentagent-channel-instagram` native DM channel | source ready (`InstagramConversationSource`, `InstagramApi::fetch_thread`), **not registered**: the native channel is not part of `serve` and the CLI does not depend on its crate, so no `instagram` card exists. Instagram DMs reach cards through `socialapi`. |
| `telegram` | `augmentagent-channel-telegram-bot` | stored only: the Bot API has no history endpoint. Replies Jarvis sent are `sent` actions on the chat and show as the owner's messages. |
| `twitter` | `augmentagent-channel-twitter` | stored only: the channel is not part of `serve` (operator `twitter poll-once` / `post` only), so it creates no cards. Its DM read is the cookie inbox snapshot, with no per-thread history call. |
| `reddit` | `augmentagent-channel-reddit` | stored only: the channel polls and logs the unread inbox but never creates a card, and its OAuth client has no message-thread read. |
| `github` | `augmentagent-channel-github` (priority notification replies) | stored only: not in this epic's scope; the card's thread is a notification thread, not a conversation API. |

## Cards that answer no conversation

These go through the same approval flow but have no message thread; the
view shows the card's own content.

| `emails.platform` | Card |
|---|---|
| `gcal` | event create / RSVP / reschedule (`calendar_*`) |
| `document-signing` | PDF signing (`document_signing`) |
| `wiki` | identity merge (`identity_merge`) |
| any | `compose` rows (new outbound message): no prior thread |

`code_mode` cards are drafts on one of the platforms above and follow that
platform's row.

## Source rules

- Exact scope: only `thread_id` on `account_id`; a source refuses another
  account and drops any message naming another thread.
- `from_me` marks the owner's messages.
- Newest `limit` messages before `before_ms`; at most about three API
  requests per read. The viewer merges, dedupes, pages and caches for 60s.
- Auth, rate-limit and challenge failures map to `SourceError` and are never
  retried. Each channel's own pacing applies: Instagram checks and records
  governor halts like its poller; LinkedIn skips an account the archive
  importer has deferred and writes each request to its request ledger as a
  live read.
- Non-text items become a short placeholder (`[photo]`, `[like]`,
  `[shared a reel]`, `[attachment]`); attachments are never downloaded.
