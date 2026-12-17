#!/usr/bin/env python3
"""Provider plugin: ChatGPT OAuth, native Gemini, and provider login presets.

Owns the `codex` and `gemini` provider kinds (delegating to the bundled
chatgpt.py and gemini.py backends) and registers interactive `/login` and
`/logout` commands for the shipped provider presets. Provider entries are
written to `config.json` atomically with owner-only permissions.
"""

import json
import os
import re
import shlex
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import chatgpt
import gemini

VERSION = "0"
USER_DIR = os.path.expanduser("~/.yak")
WRITE_LOCK = threading.Lock()
PRESETS_PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "presets.json")
_NAME_RE = re.compile(r"^[A-Za-z0-9_-]+$")
BUILTIN_KINDS = ("openai-compat", "anthropic", "responses", "gemini")


class ProviderError(Exception):
    pass


def send(obj):
    line = json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n"
    with WRITE_LOCK:
        sys.stdout.write(line)
        sys.stdout.flush()


def reply(rid, result):
    send({"id": rid, "result": result})


def fail(rid, message):
    send({"id": rid, "error": str(message)})


def user_dir():
    return USER_DIR


def config_path():
    return os.path.join(user_dir(), "config.json")


class Terminal:
    """The user's controlling terminal, separate from the protocol pipes."""

    def __init__(self):
        self.inp = None
        self.out = None
        self.fd = None
        self.available = False
        if os.name == "nt":
            try:
                self.inp = open(
                    "CONIN$", "r", encoding="utf-8", errors="replace", newline=""
                )
                self.out = open(
                    "CONOUT$", "w", encoding="utf-8", errors="replace", newline=""
                )
                self.available = True
            except OSError:
                self.available = False
        else:
            try:
                fd = os.open("/dev/tty", os.O_RDWR | os.O_NOCTTY)
                self.fd = fd
                self.inp = os.fdopen(
                    os.dup(fd),
                    "r",
                    encoding="utf-8",
                    errors="replace",
                    buffering=1,
                )
                self.out = os.fdopen(
                    fd, "w", encoding="utf-8", errors="replace", buffering=1
                )
                self.available = True
            except OSError:
                self.available = False

    @classmethod
    def open(cls):
        term = cls()
        return term if term.available else None

    def write(self, text):
        self.out.write(text)
        self.out.flush()

    def readline(self, prompt):
        self.write(prompt)
        line = self.inp.readline()
        if line == "":
            return None
        line = line.rstrip("\r\n")
        if line == "\x1b":
            return None
        return line

    def prompt(self, label, default=None):
        suffix = f" (default {default})" if default is not None else ""
        while True:
            line = self.readline(f"{label}{suffix}: ")
            if line is None:
                return None
            value = line.strip()
            if value:
                return value
            if default is not None:
                return default
            return ""

    def hidden(self, label):
        if os.name == "nt":
            self.write(f"{label}: ")
            import msvcrt

            chars = []
            while True:
                ch = msvcrt.getwch()
                if ch in ("\r", "\n"):
                    break
                if ch == "\x03":
                    raise KeyboardInterrupt
                if ch == "\x1b":
                    chars = []
                    self.write("\n")
                    return None
                if ch == "\b":
                    if chars:
                        chars.pop()
                else:
                    chars.append(ch)
            self.write("\n")
            return "".join(chars)
        import termios

        old = termios.tcgetattr(self.fd)
        new = old[:]
        new[3] &= ~termios.ECHO
        try:
            termios.tcsetattr(self.fd, termios.TCSAFLUSH, new)
            self.write(f"{label}: ")
            line = self.inp.readline()
        finally:
            termios.tcsetattr(self.fd, termios.TCSAFLUSH, old)
            self.write("\n")
        if line == "":
            return None
        value = line.rstrip("\r\n")
        if value == "\x1b":
            return None
        return value

    def close(self):
        for stream in (self.inp, self.out):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


def load_presets():
    try:
        with open(PRESETS_PATH, "r", encoding="utf-8") as f:
            root = json.load(f)
    except OSError as e:
        raise ProviderError(f"cannot read {PRESETS_PATH}: {e}")
    except ValueError as e:
        raise ProviderError(f"{PRESETS_PATH} does not parse: {e}")
    presets = root.get("presets") if isinstance(root, dict) else None
    if not isinstance(presets, list):
        raise ProviderError(f"{PRESETS_PATH} needs a presets list")
    table = {}
    for item in presets:
        if not isinstance(item, dict):
            raise ProviderError("provider preset entries must be objects")
        fields = {}
        for key in ("id", "kind", "base_url", "env"):
            value = item.get(key, "")
            if not isinstance(value, str):
                raise ProviderError(f"preset field '{key}' must be a string")
            fields[key] = value
        if not fields["id"] or not fields["kind"] or not fields["base_url"]:
            raise ProviderError("preset needs id, kind and base_url")
        table[fields["id"]] = fields
    return table


def read_config():
    path = config_path()
    try:
        with open(path, "r", encoding="utf-8") as f:
            raw = f.read()
    except FileNotFoundError:
        return {}
    except OSError as e:
        raise ProviderError(f"cannot read {path}: {e}")
    if not raw.strip():
        return {}
    try:
        root = json.loads(raw)
    except ValueError as e:
        raise ProviderError(f"{path} is not valid JSON: {e}")
    if not isinstance(root, dict):
        raise ProviderError(f"{path} root is not a JSON object")
    return root


def write_config(root):
    path = config_path()
    directory = os.path.dirname(path)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    body = json.dumps(root, ensure_ascii=False, indent=2) + "\n"
    tmp = f"{path}.tmp-{os.getpid()}-{threading.get_ident()}"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(body)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    finally:
        try:
            if os.path.exists(tmp):
                os.unlink(tmp)
        except OSError:
            pass


def provider_table(root):
    providers = root.get("providers")
    if providers is None:
        providers = {}
        root["providers"] = providers
    if not isinstance(providers, dict):
        raise ProviderError("config.json providers must be an object")
    return providers


def validate_name(name):
    if not name or not _NAME_RE.match(name):
        raise ProviderError(
            f"invalid provider name '{name}': use letters, digits, '-' or '_'"
        )


def validate_base_url(base_url):
    if not base_url.startswith(("http://", "https://")):
        raise ProviderError(
            f"invalid base URL (must start with http:// or https://): {base_url}"
        )
    if any(ch.isspace() for ch in base_url):
        raise ProviderError(f"invalid base URL (contains whitespace): {base_url}")


def next_free_name(base, providers):
    if base not in providers:
        return base
    for n in range(2, 10_000):
        candidate = f"{base}-{n}"
        if candidate not in providers:
            return candidate
    raise ProviderError(f"no free provider name left for '{base}'")


def parse_login_args(args):
    try:
        tokens = shlex.split(args)
    except ValueError as e:
        raise ProviderError(f"cannot parse arguments: {e}")
    preset_id = None
    opts = {}
    value_flags = {
        "--name": "name",
        "--key": "key",
        "--api-key": "key",
        "--kind": "kind",
        "--base-url": "base_url",
    }
    i = 0
    while i < len(tokens):
        token = tokens[i]
        if token in value_flags:
            if i + 1 >= len(tokens):
                raise ProviderError(f"missing value for {token}")
            opts[value_flags[token]] = tokens[i + 1]
            i += 2
        elif token.startswith("--"):
            raise ProviderError(
                f"unknown option {token}; usage: /login <preset> [--name NAME] [--key KEY]"
            )
        elif preset_id is None:
            preset_id = token
            i += 1
        else:
            raise ProviderError(
                "unexpected argument; usage: /login <preset> [--name NAME] [--key KEY]"
            )
    return preset_id, opts


def model_list_url(kind, base_url):
    base = base_url.rstrip("/")
    overrides = {
        "https://opencode.ai/inference/go/openai/v1": "https://opencode.ai/inference/go/v1/models",
        "https://opencode.ai/inference/go/anthropic": "https://opencode.ai/inference/go/v1/models",
        "https://opencode.ai/inference/openai/v1": "https://opencode.ai/inference/v1/models",
        "https://opencode.ai/inference/anthropic": "https://opencode.ai/inference/v1/models",
    }
    if base in overrides:
        return overrides[base]
    if kind == "anthropic":
        return f"{base}/v1/models"
    return f"{base}/models"


def fetch_models(kind, base_url, api_key):
    url = model_list_url(kind, base_url)
    headers = {"Accept": "application/json", "User-Agent": f"yak/{VERSION}"}
    if api_key:
        if kind == "gemini":
            headers["x-goog-api-key"] = api_key
        elif kind == "anthropic":
            headers["x-api-key"] = api_key
            headers["anthropic-version"] = "2023-06-01"
        else:
            headers["Authorization"] = f"Bearer {api_key}"
    models = []
    page = url
    seen_tokens = set()
    while True:
        request = urllib.request.Request(page, headers=headers, method="GET")
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                payload = json.loads(response.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            return None, f"HTTP {e.code} from {page}"
        except Exception as e:
            return None, f"{e} ({page})"
        entries = payload.get("data") if isinstance(payload, dict) else None
        if not isinstance(entries, list) and isinstance(payload, dict):
            entries = payload.get("models")
        if not isinstance(entries, list):
            return None, f"no model list in response from {page}"
        for item in entries:
            if not isinstance(item, dict):
                continue
            if kind == "gemini":
                methods = item.get("supportedGenerationMethods")
                if isinstance(methods, list) and "generateContent" not in methods:
                    continue
            model_id = item.get("id") or item.get("name")
            if not isinstance(model_id, str):
                continue
            if model_id.startswith("models/"):
                model_id = model_id[len("models/") :]
            if model_id:
                models.append(model_id)
        token = payload.get("nextPageToken") if isinstance(payload, dict) else None
        if not isinstance(token, str) or not token:
            break
        if token in seen_tokens:
            break
        seen_tokens.add(token)
        page = f"{url}?pageToken={urllib.parse.quote(token, safe='-_.~')}"
    return sorted(set(models)), None


def choose_preset(term, presets):
    names = sorted(presets)
    term.write("Choose a provider:\n")
    for index, name in enumerate(names, 1):
        preset = presets[name]
        env = f"  ${preset['env']}" if preset["env"] else ""
        term.write(
            f"  {index:>2}. {name:<26} {preset['kind']:<13} {preset['base_url']}{env}\n"
        )
    custom_index = len(names) + 1
    term.write(f"  {custom_index:>2}. custom\n")
    while True:
        choice = term.prompt("Provider (number or name, empty cancels)")
        if choice is None:
            raise ProviderError("cancelled")
        choice = choice.strip()
        if not choice:
            raise ProviderError("cancelled")
        if choice.isdigit():
            index = int(choice)
            if 1 <= index <= len(names):
                return names[index - 1]
            if index == custom_index:
                return "custom"
        else:
            lowered = choice.lower()
            if lowered == "custom":
                return "custom"
            for name in names:
                if name.lower() == lowered:
                    return name
        term.write("unknown choice; enter a listed number or name\n")


def choose_model(term, kind, base_url, real_key):
    models, error = fetch_models(kind, base_url, real_key)
    if error is not None:
        term.write(f"could not fetch models: {error}\n")
        models = []
    if models:
        shown = models[:50]
        term.write(f"Models from {model_list_url(kind, base_url)}:\n")
        for index, model in enumerate(shown, 1):
            term.write(f"  {index:>3}. {model}\n")
        if len(models) > len(shown):
            term.write(f"  ... and {len(models) - len(shown)} more; type a model id\n")
        while True:
            choice = term.prompt("Default model (number or id, empty to pick later)")
            if choice is None:
                raise ProviderError("cancelled")
            choice = choice.strip()
            if not choice:
                return None
            if choice.isdigit():
                index = int(choice)
                if 1 <= index <= len(shown):
                    return shown[index - 1]
            if choice in models:
                return choice
            term.write("unknown model; enter a listed number or exact id\n")
    choice = term.prompt("Model id (empty to pick later with /model)")
    if choice is None:
        raise ProviderError("cancelled")
    return choice.strip() or None


def interactive_login(term, presets):
    preset_id = choose_preset(term, presets)
    if preset_id == "chatgpt":
        return chatgpt.login_command("")
    root = read_config()
    providers = provider_table(root)
    if preset_id == "custom":
        name = term.prompt("Provider name (e.g. my-proxy)")
        if name is None:
            raise ProviderError("cancelled")
        name = name.strip()
        validate_name(name)
        if name in providers:
            raise ProviderError(
                f"provider '{name}' is already configured; choose another name or /logout {name}"
            )
        kind = term.prompt(
            f"Kind [{'/'.join(BUILTIN_KINDS)}]", default="openai-compat"
        )
        if kind is None:
            raise ProviderError("cancelled")
        if kind not in BUILTIN_KINDS:
            raise ProviderError(f"kind must be one of {', '.join(BUILTIN_KINDS)}")
        base_url = term.prompt("Base URL")
        if base_url is None:
            raise ProviderError("cancelled")
        base_url = base_url.strip()
        validate_base_url(base_url)
        env = ""
    else:
        preset = presets[preset_id]
        kind = preset["kind"]
        base_url = preset["base_url"]
        env = preset["env"]
        default_name = next_free_name(preset_id, providers)
        name = term.prompt("Provider name", default=default_name)
        if name is None:
            raise ProviderError("cancelled")
        name = name.strip()
        validate_name(name)
        if name in providers:
            raise ProviderError(
                f"provider '{name}' is already configured; choose another name or /logout {name}"
            )
    if env and env in os.environ:
        key_label = f"API key (empty uses ${{{env}}}, esc cancels)"
    else:
        key_label = "API key (empty for none, esc cancels)"
    typed_key = term.hidden(key_label)
    if typed_key is None:
        raise ProviderError("cancelled")
    typed_key = typed_key.strip()
    if typed_key:
        api_key = typed_key
        real_key = typed_key
    elif env and env in os.environ:
        api_key = "${" + env + "}"
        real_key = os.environ.get(env, "")
    elif env:
        raise ProviderError(
            f"environment variable {env} is not set; enter an API key or export it first"
        )
    else:
        api_key = None
        real_key = ""
    model = choose_model(term, kind, base_url, real_key)
    entry = {"kind": kind, "base_url": base_url}
    if api_key is not None:
        entry["api_key"] = api_key
    providers[name] = entry
    if model:
        models = root.get("models")
        if not isinstance(models, dict):
            models = {}
            root["models"] = models
        models["default"] = f"{name}/{model}"
    write_config(root)
    lines = [
        f"Configured provider '{name}' in {config_path()} "
        f"(kind {kind}, base_url {base_url})."
    ]
    if model:
        lines.append(f"Default model set to {name}/{model}.")
    else:
        lines.append("Run /model to pick a model.")
    return "\n".join(lines)


def login_command(args):
    args = args.strip()
    if args.startswith(("http://", "https://")):
        return chatgpt.login_command(args)
    if args in ("--list", "list"):
        presets = load_presets()
        names = sorted(presets)
        return (
            "Provider presets:\n  "
            + " ".join(names)
            + "\nInteractive: /login\n"
            + "Usage: /login <preset> [--name NAME] [--key API_KEY]\n"
            + "Custom: /login custom --name NAME --kind KIND --base-url URL [--key API_KEY]\n"
            + "ChatGPT: /login chatgpt starts the browser sign-in; /login <redirect URL> finishes it."
        )
    if not args:
        term = Terminal.open()
        if term is None:
            raise ProviderError(
                "interactive /login needs a terminal; use /login --list or /login <preset>"
            )
        try:
            return interactive_login(term, load_presets())
        finally:
            term.close()
    preset_id, opts = parse_login_args(args)
    if preset_id == "chatgpt":
        return chatgpt.login_command("")
    root = read_config()
    providers = provider_table(root)
    if preset_id is None or preset_id == "custom":
        name = opts.get("name", "")
        kind = opts.get("kind", "openai-compat")
        base_url = opts.get("base_url", "")
        if not name or not base_url:
            raise ProviderError(
                "usage: /login custom --name NAME --kind KIND --base-url URL [--key API_KEY]"
            )
        validate_name(name)
        if name in providers:
            raise ProviderError(
                f"provider '{name}' is already configured; pass another --name or run /logout {name} first"
            )
        api_key = opts.get("key")
    else:
        presets = load_presets()
        preset = presets.get(preset_id)
        if preset is None:
            raise ProviderError(
                f"unknown provider preset '{preset_id}'; run /login --list to see the presets"
            )
        kind = preset["kind"]
        base_url = preset["base_url"]
        name = opts.get("name")
        if name is None:
            name = next_free_name(preset_id, providers)
        validate_name(name)
        if name in providers:
            raise ProviderError(
                f"provider '{name}' is already configured; pass another --name or run /logout {name} first"
            )
        if "key" in opts:
            api_key = opts["key"]
        elif preset["env"]:
            env = preset["env"]
            if env not in os.environ:
                raise ProviderError(
                    f"environment variable {env} is not set; export it or pass --key"
                )
            api_key = "${" + env + "}"
        else:
            api_key = None
    validate_base_url(base_url)
    entry = {"kind": kind, "base_url": base_url}
    if api_key is not None:
        entry["api_key"] = api_key
    providers[name] = entry
    write_config(root)
    return (
        f"Configured provider '{name}' in {config_path()} "
        f"(kind {kind}, base_url {base_url}).\n"
        "Run /model to pick a model."
    )


def remove_provider(name):
    if name == "chatgpt":
        return chatgpt.logout_command()
    root = read_config()
    providers = root.get("providers")
    if not isinstance(providers, dict) or name not in providers:
        raise ProviderError(f"provider '{name}' is not configured in {config_path()}")
    providers.pop(name)
    cleared = False
    models = root.get("models")
    default = models.get("default") if isinstance(models, dict) else None
    if isinstance(default, str) and default.startswith(name + "/"):
        models.pop("default", None)
        models.pop("thinking", None)
        cleared = True
    write_config(root)
    lines = [f"removed provider '{name}' from {config_path()}"]
    if cleared:
        lines.append(f"cleared the default model (pointed at {name}/)")
    return "\n".join(lines)


def logout_command(args):
    try:
        tokens = shlex.split(args)
    except ValueError as e:
        raise ProviderError(f"cannot parse arguments: {e}")
    if len(tokens) > 1:
        raise ProviderError("usage: /logout [provider]")
    if tokens:
        return remove_provider(tokens[0])
    term = Terminal.open()
    if term is None:
        raise ProviderError(
            "interactive /logout needs a terminal; pass /logout <name>"
        )
    try:
        root = read_config()
        providers = root.get("providers") if isinstance(root.get("providers"), dict) else {}
        names = sorted(providers)
        if not names:
            raise ProviderError(
                f"no providers configured in {config_path()}; pass /logout chatgpt to remove a ChatGPT sign-in"
            )
        term.write("Remove a provider:\n")
        for index, name in enumerate(names, 1):
            provider = providers.get(name) or {}
            term.write(
                f"  {index:>2}. {name:<26} {provider.get('kind', '?')}  {provider.get('base_url', '')}\n"
            )
        while True:
            choice = term.prompt("Provider (number or name, empty cancels)")
            if choice is None:
                raise ProviderError("cancelled")
            choice = choice.strip()
            if not choice:
                raise ProviderError("cancelled")
            if choice.isdigit():
                index = int(choice)
                if 1 <= index <= len(names):
                    return remove_provider(names[index - 1])
            else:
                for name in names:
                    if name.lower() == choice.lower():
                        return remove_provider(name)
            term.write("unknown choice; enter a listed number or name\n")
    finally:
        term.close()


def handle_command(req):
    rid = req.get("id")
    name = req.get("name")
    args = req.get("args") or ""
    try:
        if name == "login":
            reply(rid, login_command(args))
        elif name == "logout":
            reply(rid, logout_command(args))
        else:
            raise ProviderError(f"unknown command '{name}'")
    except ProviderError as e:
        fail(rid, e)
    except Exception as e:
        fail(rid, e)


def handle_provider(req):
    rid = req.get("id")
    action = req.get("action")
    params = req.get("params") or {}
    provider = params.get("provider") or {}
    kind = provider.get("kind")
    try:
        if action == "prepare":
            chatgpt.handle_provider(req)
            return
        if action == "stream":
            gemini.handle_provider(req)
            return
        if action in ("models", "model_info"):
            if kind == "codex":
                chatgpt.handle_provider(req)
            elif kind == "gemini":
                gemini.handle_provider(req)
            else:
                raise ProviderError(f"unsupported provider kind '{kind}'")
            return
        raise ProviderError(f"unknown provider action '{action}'")
    except ProviderError as e:
        fail(rid, e)
    except Exception as e:
        fail(rid, e)


def initialize(req):
    global VERSION, USER_DIR
    params = req.get("params") or {}
    VERSION = params.get("version", "0")
    USER_DIR = params.get("user_dir") or os.path.expanduser("~/.yak")
    for module in (chatgpt, gemini):
        module.VERSION = VERSION
        module.USER_DIR = USER_DIR
        module.WRITE_LOCK = WRITE_LOCK
    reply(
        req.get("id"),
        {
            "providers": [
                {
                    "kind": "codex",
                    "wire": "responses",
                    "options": {
                        "force_stream": "true",
                        "strict_null_tools": "true",
                        "disable_mid_convo_effort": "true",
                        "auto_prompt_cache_key": "true",
                    },
                },
                {"kind": "gemini", "wire": "native"},
            ],
            "commands": ["login", "logout"],
        },
    )


def handle_message(req):
    kind = req.get("type")
    if kind == "initialize":
        initialize(req)
    elif kind == "provider":
        handle_provider(req)
    elif kind == "run_command":
        handle_command(req)
    elif kind == "interrupt":
        gemini.handle_message(req)
    elif kind == "shutdown":
        chatgpt.handle_message(req)
        gemini.handle_message(req)
        return False
    return True


def main():
    global VERSION, USER_DIR
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        stream.reconfigure(encoding="utf-8")
    chatgpt.WRITE_LOCK = WRITE_LOCK
    gemini.WRITE_LOCK = WRITE_LOCK
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        if not handle_message(req):
            break


if __name__ == "__main__":
    main()
