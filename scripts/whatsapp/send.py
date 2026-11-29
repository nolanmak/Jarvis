#!/usr/bin/env python3
"""Send approved WhatsApp messages queued by the agent; run on the Mac with WhatsApp Desktop."""
import argparse
from pathlib import Path
import sys

from whatsapp_send import DEFAULT_CHAT_WAIT_S, AgentError, Sender, WhatsappAgentCli

DEFAULT_STATE = Path.home() / ".local/state/augmentagent/whatsapp-send"


def parser():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--agent-dir", required=True,
                    help="absolute path of the agent checkout (on the remote host with --remote)")
    ap.add_argument("--remote", help="[user@]host of a remote agent, reached with SSH batch mode")
    ap.add_argument("--binary", default="target/release/augmentagent",
                    help="agent binary, relative to --agent-dir unless absolute")
    ap.add_argument("--state-dir", type=lambda p: Path(p).expanduser().resolve(),
                    default=DEFAULT_STATE)
    ap.add_argument("--max-items", type=int, default=5)
    ap.add_argument("--chat-wait", type=float, default=DEFAULT_CHAT_WAIT_S, metavar="SECONDS",
                    help="how long WhatsApp gets to open the chat before Return is pressed")
    return ap


def main(argv=None, sender_factory=Sender, agent_factory=WhatsappAgentCli):
    ap = parser()
    args = ap.parse_args(argv)
    try:
        agent = agent_factory(agent_dir=args.agent_dir, binary=args.binary, remote=args.remote)
    except ValueError as error:
        ap.error(str(error))
    sender = sender_factory(agent, args.state_dir, chat_wait_s=args.chat_wait,
                            max_items=args.max_items)
    try:
        sender.run_once()
    except AgentError as error:
        print(f"agent unavailable: {error}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
