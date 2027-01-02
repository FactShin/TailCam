"""Keys and logins from the command line, and which of them does the thinking."""

from __future__ import annotations

import asyncio
import getpass
import os
import subprocess
from collections.abc import Callable
from dataclasses import dataclass

from tailcam.jarvis import chatgpt_login
from tailcam.jarvis.brains import BrainError, claude_key, claude_login
from tailcam.jarvis.config import BRAINS, Config, Store, command
from tailcam.jarvis.sessions import check_brain, check_key


@dataclass(frozen=True)
class Way:
    title: str
    cost: str


WAYS = {
    "chatgpt": Way("ChatGPT login", "uses your ChatGPT plan"),
    "claude": Way("Claude login", "uses your Claude plan, through your own Claude Code"),
    "openai-key": Way("OpenAI API key", "you pay for what you use; the voice's key does it"),
    "claude-key": Way("Anthropic API key", "you pay for what you use"),
}


def ask(how: Callable[[str], str], prompt: str) -> str:
    try:
        return how(prompt)
    except EOFError:
        print()
        return ""


# keys


def ask_for_openai_key(store: Store) -> bool:
    """True if there is a key afterwards."""
    print("  Make one at https://platform.openai.com/api-keys. The account needs credit on it.")
    return _ask_for_key(
        have=bool(store.secrets.openai_key),
        maker="OpenAI",
        starts="sk-",
        check=lambda key: " ".join(asyncio.run(check_key(key, _openai_brain(store.config)))).strip(),
        save=lambda key: store.save_secrets(openai_key=key),
    )


def _openai_brain(config: Config) -> str:
    return config.brain_model if config.brain == "openai-key" else ""


def _ask_for_anthropic_key(store: Store) -> bool:
    print("  Make one at https://platform.claude.com/settings/keys. The account needs credit on it.")
    return _ask_for_key(
        have=bool(store.secrets.anthropic_key),
        maker="Anthropic",
        starts="sk-ant-",
        check=lambda key: asyncio.run(claude_key.check_key(key, store.config.claude_model)),
        save=lambda key: store.save_secrets(anthropic_key=key),
    )


def _ask_for_key(
    *, have: bool, maker: str, starts: str, check: Callable[[str], str], save: Callable[[str], None]
) -> bool:
    print("  Paste it below and press Enter. Nothing shows while you paste; that is normal.")
    print("  If Ctrl+V does nothing, right-click instead.")
    print("  Press Enter alone to " + ("keep the key you saved before." if have else "do this later."))
    while True:
        key = _clean_key(ask(getpass.getpass, "  Key: "))
        if not key:
            print("  Kept the saved key.\n" if have else "  No key yet.\n")
            return have
        if not key.startswith(starts) or len(key) < 20 or (maker == "OpenAI" and key.startswith("sk-ant-")):
            print(f"  That doesn't look like an {maker} key. They start with {starts} and are long. Try again.")
            continue
        print(f"  Checking it with {maker}...")
        problem = check(key)
        if "does not accept" in problem:
            print(f"  {maker} does not accept that key. Copy the whole key and try again.")
            continue
        save(key)
        print(f"  Saved, but: {problem}\n" if problem else "  The key works. Saved.\n")
        return True


def _clean_key(text: str) -> str:
    # A Ctrl+V that the window didn't understand arrives as a control character.
    return "".join(char for char in text if char.isprintable()).strip().strip("\"'")


# logins


def _sign_in_to_chatgpt(store: Store) -> bool:
    before, other = store.chatgpt, False
    if who := before.get("email") or before.get("client_id"):
        print(f"  You used {who} before.")
        answer = ask(input, "  Enter to go on with it, or type 'other' for another account: ").strip().lower()
        other = answer.startswith("o")
        if not other and before.get("access_token") and not asyncio.run(chatgpt_login.check_login(store)):
            print("  You are still signed in.\n")
            return True
    try:
        if chatgpt_login.has_browser():
            print("  Continue with ChatGPT in your browser, which opens now. Jarvis never sees your password.")
            asyncio.run(chatgpt_login.sign_in(store, _show_address, other=other))
        else:
            _sign_in_elsewhere(store, other=other)
    except chatgpt_login.LoginError as exc:
        print(f"  {exc}\n")
        return False
    if problem := asyncio.run(chatgpt_login.check_login(store)):
        print(f"  You are signed in, but: {problem}\n")
        return False
    if chatgpt_login.PLAN not in before.get("scopes", []):
        print("  You're using your ChatGPT plan. The questions Jarvis thinks about count toward it.")
    print(f"  Signed in as {store.chatgpt.get('email') or 'you'}. Manage usage: {chatgpt_login.USAGE}\n")
    return True


def _sign_in_elsewhere(store: Store, *, other: bool) -> None:
    """For a computer without a screen, or one reached over SSH."""
    attempt = chatgpt_login.Attempt(store, other=other)
    print("  Open this address in the browser of any computer or phone, and continue with ChatGPT there.")
    print("  Jarvis never sees your password.\n")
    print(f"{attempt.url}\n")
    print("  At the end the browser can't open a page at 127.0.0.1. That is right: the answer is in its address.")
    while True:
        address = ask(input, "  Copy the whole address of that page, paste it here and press Enter: ").strip()
        if not address:
            raise chatgpt_login.LoginError("Nothing was pasted.")
        if given := attempt.answer_in(address):
            break
        print("  That isn't the address of that page. It starts with http://127.0.0.1 and is long.")
    asyncio.run(attempt.finish(store, given))


def _show_address(url: str) -> None:
    print("  If no browser opens, open this address on this same computer:\n")
    print(f"{url}\n")


def _sign_in_to_claude(store: Store) -> bool:
    """Anthropic's own program asks for the login and keeps it. Jarvis only starts it."""
    del store
    claude = claude_login.program()
    if not claude:
        print("  The Claude login works through Claude Code, Anthropic's own program, and it isn't installed here.")
        print("  Install it with this line, open a new window, and run this again:")
        if os.name == "nt":
            print("    irm https://claude.ai/install.ps1 | iex")
        else:
            print("    curl -fsSL https://claude.ai/install.sh | bash")
        print("  About Claude Code: https://claude.com/claude-code\n")
        return False
    problem = asyncio.run(claude_login.check_login())
    if problem:
        print("  Claude Code opens your browser now. Sign in there with your Claude account.\n")
        try:
            subprocess.run([claude, "auth", "login"], env=claude_login.environment(), check=False)
        except OSError as exc:
            print(f"  Claude Code could not be started: {exc}\n")
            return False
        print()
        problem = asyncio.run(claude_login.check_login())
    if problem:
        print(f"  {problem}\n")
        return False
    print(f"  {_who()}\n")
    return True


def _who() -> str:
    try:
        said = asyncio.run(claude_login.sign_in_status())
    except BrainError:
        said = {}
    who, plan = said.get("email"), said.get("subscriptionType")
    return "Claude Code is signed in" + (f" as {who}" if who else "") + (f", on the {plan} plan." if plan else ".")


def _use_openai_key(store: Store) -> bool:
    if store.secrets.openai_key:
        print("  This is the key the voice uses, and it is saved already.")
    return ask_for_openai_key(store)


_LOGINS: dict[str, Callable[[Store], bool]] = {
    "chatgpt": _sign_in_to_chatgpt,
    "claude": _sign_in_to_claude,
    "openai-key": _use_openai_key,
    "claude-key": _ask_for_anthropic_key,
}


# the commands


def login(store: Store, name: str | None) -> int:
    if name is None:
        print("\nWhat should do the thinking? The voice itself always uses the OpenAI API key.\n")
        name = _choose(store)
        if name is None:
            return 0
    print(f"\n{WAYS[name].title}: {WAYS[name].cost}")
    if not _LOGINS[name](store):
        print(f"  Nothing changed. {_now_using(store)}\n")
        return 1
    _use(store, name)
    return 0


def _use(store: Store, name: str) -> None:
    store.save_config(brain=name)
    print(f"  {_now_using(store)} It starts with the next session.")
    if not store.secrets.openai_key:
        print(f"  The voice still needs an OpenAI API key: {command('setup')}")
    print()


def _now_using(store: Store) -> str:
    return f"Jarvis thinks with your {WAYS[store.config.brain].title}."


def _choose(store: Store) -> str | None:
    """None to leave it as it is."""
    current = store.config.brain
    for number, name in enumerate(WAYS, 1):
        mark = "   <- now" if name == current else ""
        print(f"  {number}. {WAYS[name].title}: {WAYS[name].cost}{mark}")
    while True:
        answer = ask(input, "\n  Number, or Enter to leave it as it is: ").strip().lower()
        if not answer:
            print(f"  {_now_using(store)}\n")
            return None
        if answer in WAYS:
            return answer
        if answer.isdecimal() and 1 <= int(answer) <= len(WAYS):
            return list(WAYS)[int(answer) - 1]
        print("  Type one of the numbers above.")


def choose_brain_in_setup(store: Store) -> None:
    print("  It answers the hard questions, looks things up and uses your cameras.")
    name = _choose(store)
    if name is None or (name == "openai-key" and store.secrets.openai_key):
        if name:
            _use(store, name)
        return
    print()
    if _LOGINS[name](store):
        _use(store, name)
    else:
        print(f"  {_now_using(store)} To try again: {command(f'login {name}')}\n")


def logout(store: Store, name: str) -> int:
    print()
    if name == "claude":
        print("  Jarvis holds nothing of your Claude login, so there is nothing to remove here.")
        print("  To sign Claude Code itself out on this computer, run: claude auth logout")
    elif name == "chatgpt":
        if asyncio.run(chatgpt_login.sign_out(store)):
            print("  Jarvis is signed out of ChatGPT.")
        else:
            print("  The ChatGPT login is gone from this computer, but OpenAI didn't confirm that it has ended.")
            print(f"  To be sure, disconnect Jarvis in ChatGPT's settings: {chatgpt_login.USAGE}")
    elif name == "openai-key":
        store.save_secrets(openai_key="")
        print("  The OpenAI key is gone from this computer. Jarvis can't talk without one.")
    else:
        store.save_secrets(anthropic_key="")
        print("  The Anthropic key is gone from this computer.")
    if name.endswith("-key"):
        print("  It still works elsewhere until you delete it where you made it.")
    if store.config.brain == name != "openai-key":
        store.save_config(brain="openai-key")
        print(f"  {_now_using(store)}")
    print()
    return 0


def show_brain(store: Store, name: str | None) -> int:
    """Without a name, how each of them is doing."""
    print()
    if name is not None:
        if problem := asyncio.run(check_brain(store, name)):
            print(f"  {problem}\n  To set it up: {command(f'login {name}')}\n")
            return 1
        _use(store, name)
        return 0
    problems = asyncio.run(_problems(store))
    for name, problem in zip(BRAINS, problems, strict=True):
        print(f"  {'*' if name == store.config.brain else ' '} {name:<11} {problem or 'ready'}")
    print(f"\n  {_now_using(store)} Change it with: {command('brain <name>')}\n")
    return 0


async def _problems(store: Store) -> list[str]:
    return await asyncio.gather(*(check_brain(store, name) for name in BRAINS))
