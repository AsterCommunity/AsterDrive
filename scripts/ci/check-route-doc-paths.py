#!/usr/bin/env python3
"""Pin every utoipa doc path (`path = "..."`) to its actix-web registration.

Each REST endpoint is written twice by hand: the OpenAPI path in
`#[aster_forge_api_docs_macros::path(..., path = "/api/...")]` on the handler, and the
actix-web `web::scope(...)` / `web::resource(...)` / `.route(...)` registration nested
through the service builders and scopes. Nothing compiled checks that the two agree, so a
route rename can silently drift the OpenAPI document away from what the server actually
serves. This guard resolves the registration tree statically, joins scope prefixes, and
fails on any difference in either direction.

Scope: every annotation and registration whose path starts with `/api/` — the public
project tree (`/api/v1/...`) and the follower internal protocol tree
(`/api/v1/internal/...`). Root-level or differently prefixed services (health probes,
`/api-docs` and Swagger UI, WebDAV, `/d` and `/pv` direct links, and the embedded
frontend) are out of scope; a stated limit, not a claim nothing else exists.

Resolution is a static walker tuned to this repository's idioms; anything it cannot
interpret under an `/api/` subtree is an error, never a silent skip:

* the roots are `crate::api::primary::configure_primary` in `src/api/primary.rs` and
  `crate::api::follower::configure_follower` in `src/api/follower.rs`;
* `cfg.route("P", web::method().to(H))` registers `(METHOD, prefix + P)`;
* `web::scope("P")` / `web::resource("P")` descend with the joined prefix; a path may be
  a string literal or a string `const` (resolved through `const NAME: &str = "..."`);
* `.service(f(...))` follows a local scope/resource builder (the function's tail
  expression), including module-qualified paths; `.configure(...)` follows a closure or
  named function;
* `#[cfg(test)]` modules and test-only files (`tests.rs`, `test_support.rs`, `tests/`,
  `test_support/`, `*_tests.rs`) are skipped; every `#[cfg(...)]`-gated production
  variant counts.

Limits: route paths must be string literals or string constants; a route builder whose
method the walker cannot name fails inside the `/api/` trees; foreign service factories
under the root or out-of-scope subtrees are ignored, because their prefixes are unknown
and the subtree is outside the guard's scope.

Sources are read through `git ls-files --cached --others --exclude-standard`, so a new
route file is included before `git add`; CI checks out only tracked files, so both views
agree there.

ALLOW_UNDOCUMENTED lists registered `(METHOD, path)` pairs that intentionally carry no
doc annotation, each with its reason. It only shrinks: a stale entry fails the guard, as
does an annotation with no registration and a registration with no annotation.

    python3 scripts/ci/check-route-doc-paths.py [--root <repository>]
"""
import bisect
import pathlib
import re
import subprocess
import sys
import unittest
from collections import namedtuple

HTTP_METHODS = frozenset(
    {"get", "post", "put", "delete", "patch", "head", "options", "trace", "connect"}
)

# Registered pairs that intentionally have no utoipa annotation; the list only shrinks
# (a stale entry fails the guard).
ALLOW_UNDOCUMENTED = {
    # Internal node-to-node protocol: signed/presigned wire endpoints intentionally absent
    # from the public OpenAPI document.
    ("DELETE", "/api/v1/internal/storage/objects/{tail:.*}"): "internal storage protocol route",
    ("DELETE", "/api/v1/internal/storage/targets/{target_key}"): "internal storage protocol route",
    ("GET", "/api/v1/internal/remote-node-control/binding-state"): "internal control-plane route",
    ("GET", "/api/v1/internal/remote-tunnel/connect"): "internal reverse-tunnel route",
    ("GET", "/api/v1/internal/storage/capabilities"): "internal storage protocol route",
    ("GET", "/api/v1/internal/storage/capacity"): "internal storage protocol route",
    ("GET", "/api/v1/internal/storage/objects"): "internal storage protocol route",
    ("GET", "/api/v1/internal/storage/objects/{tail:.*}"): "internal storage protocol route",
    ("GET", "/api/v1/internal/storage/objects/{tail:.*}/metadata"): "internal storage protocol route",
    ("GET", "/api/v1/internal/storage/target-connectors"): "internal storage protocol route",
    ("GET", "/api/v1/internal/storage/targets"): "internal storage protocol route",
    ("HEAD", "/api/v1/internal/storage/objects/{tail:.*}"): "internal storage protocol route",
    ("PATCH", "/api/v1/internal/storage/targets/{target_key}"): "internal storage protocol route",
    ("POST", "/api/v1/internal/remote-tunnel/complete"): "internal reverse-tunnel route",
    ("POST", "/api/v1/internal/remote-tunnel/poll"): "internal reverse-tunnel route",
    ("POST", "/api/v1/internal/remote-tunnel/proxy/{remote_node_id}"): "internal reverse-tunnel route",
    ("POST", "/api/v1/internal/storage/compose"): "internal storage protocol route",
    ("POST", "/api/v1/internal/storage/targets"): "internal storage protocol route",
    ("PUT", "/api/v1/internal/storage/binding"): "internal storage protocol route",
    ("PUT", "/api/v1/internal/storage/objects/{tail:.*}"): "internal storage protocol route",
    # WOPI wire endpoints respond with WOPI status/header semantics; only CheckFileInfo is
    # part of the panel-facing OpenAPI document.
    ("GET", "/api/v1/wopi/files/{id}/contents"): "WOPI protocol endpoint outside the REST document",
    ("POST", "/api/v1/wopi/files/{id}"): "WOPI protocol endpoint outside the REST document",
    ("POST", "/api/v1/wopi/files/{id}/contents"): "WOPI protocol endpoint outside the REST document",
    # Server-sent event stream has no JSON response schema.
    ("GET", "/api/v1/auth/events/storage"): "SSE stream endpoint with no JSON response schema",
    # Browser account-link handoff for external sign-in; not part of the generated SDK surface.
    ("GET", "/api/v1/auth/external-auth/link"): "browser external-link handoff page endpoint",
    ("POST", "/api/v1/auth/external-auth/link"): "browser external-link handoff page endpoint",
    ("POST", "/api/v1/auth/external-auth/link/decline"): "browser external-link handoff page endpoint",
    # Entity tag binding endpoints are served for the panel but intentionally excluded from
    # the documented REST surface.
    ("DELETE", "/api/v1/tags/{tag_id}/batch"): "entity tag binding endpoint",
    ("DELETE", "/api/v1/tags/{tag_id}/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("DELETE", "/api/v1/teams/{team_id}/tags/{tag_id}/batch"): "entity tag binding endpoint",
    ("DELETE", "/api/v1/teams/{team_id}/tags/{tag_id}/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("GET", "/api/v1/tags/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("GET", "/api/v1/teams/{team_id}/tags/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("PUT", "/api/v1/tags/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("PUT", "/api/v1/tags/{tag_id}/batch"): "entity tag binding endpoint",
    ("PUT", "/api/v1/tags/{tag_id}/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("PUT", "/api/v1/teams/{team_id}/tags/{entity_type}/{entity_id}"): "entity tag binding endpoint",
    ("PUT", "/api/v1/teams/{team_id}/tags/{tag_id}/batch"): "entity tag binding endpoint",
    ("PUT", "/api/v1/teams/{team_id}/tags/{tag_id}/{entity_type}/{entity_id}"): "entity tag binding endpoint",
}

# actix-web ServiceConfig / Scope methods that add no route; anything else on a config or
# scope receiver is an error so a registration can never hide behind an unknown method.
NO_ROUTE_METHODS = frozenset(
    {"app_data", "app_data_factory", "data", "default_service", "wrap", "guard", "external"}
)


class Token(namedtuple("Token", "kind text start value", defaults=(None,))):
    """One lexical token: `kind` is id/str/num/punct, `text` the raw text, `start` the
    byte offset, and strings carry their decoded `value`."""


IDENT = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
NUMBER = re.compile(r"[0-9][A-Za-z0-9_]*")
PLAIN_STRING = re.compile(r'(?:b|c)?"')
RAW_STRING = re.compile(r'(?:b|c)?r(#*)"')
PUNCT_TWO = ("::", "->")
PUNCT_ONE = "#[](){}<>,;.=&|:?!*+-/%^@"


def _skip_string(source, index):
    """The (token, end) for the string literal starting at `index`, or None."""
    raw = RAW_STRING.match(source, index)
    if raw:
        terminator = '"' + raw.group(1)
        end = source.find(terminator, raw.end())
        if end == -1:
            return None
        return (
            Token("str", source[index : end + len(terminator)], index, source[raw.end() : end]),
            end + len(terminator),
        )
    if not PLAIN_STRING.match(source, index):
        return None
    escapes = {"\\n": "\n", "\\t": "\t", "\\r": "\r", "\\\\": "\\", '\\"': '"', "\\0": "\0"}
    chunks = []
    i = index + 1
    while i < len(source):
        if source[i] == "\\":
            escape = source[i : i + 2]
            chunks.append(escapes.get(escape, escape))
            i += 2
        elif source[i] == '"':
            return Token("str", source[index : i + 1], index, "".join(chunks)), i + 1
        else:
            chunks.append(source[i])
            i += 1
    return None


def _skip_char_or_lifetime(source, index):
    """The end of the char literal (or lifetime) whose `'` is at `index`."""
    if source.startswith("\\", index + 1):
        return source.find("'", index + 2) + 1
    m = IDENT.match(source, index + 1)
    # `'a'` is a char literal; otherwise a lifetime like `'static`.
    if m and m.end() < len(source) and source[m.end()] == "'":
        return m.end() + 1
    return m.end() if m else index + 1


def lex(source):
    """The token stream of one Rust file (comments and whitespace dropped)."""
    tokens = []
    index = 0
    length = len(source)
    while index < length:
        ch = source[index]
        if ch in " \t\r\n":
            index += 1
        elif source.startswith("//", index):
            end = source.find("\n", index)
            index = length if end == -1 else end + 1
        elif source.startswith("/*", index):
            depth = 0
            while index < length:
                if source.startswith("/*", index):
                    depth += 1
                    index += 2
                elif source.startswith("*/", index):
                    depth -= 1
                    index += 2
                    if depth == 0:
                        break
            else:
                index = length
        elif ch == "'":
            end = _skip_char_or_lifetime(source, index)
            index = end
        elif IDENT.match(ch):
            m = IDENT.match(source, index)
            tokens.append(Token("id", m.group(), index))
            index = m.end()
        elif NUMBER.match(ch):
            m = NUMBER.match(source, index)
            tokens.append(Token("num", m.group(), index))
            index = m.end()
        else:
            string = _skip_string(source, index)
            if string:
                tokens.append(string[0])
                index = string[1]
            else:
                two = source[index : index + 2]
                if two in PUNCT_TWO:
                    tokens.append(Token("punct", two, index))
                    index += 2
                elif ch in PUNCT_ONE:
                    tokens.append(Token("punct", ch, index))
                    index += 1
                else:
                    index += 1
    return tokens


def match_delim(tokens, index):
    """The index of the delimiter matching the `(`/`[`/`{` at `index`."""
    opener = tokens[index].text
    closer = {"(": ")", "[": "]", "{": "}"}[opener]
    depth = 0
    for i in range(index, len(tokens)):
        text = tokens[i].text
        if text == opener:
            depth += 1
        elif text == closer:
            depth -= 1
            if depth == 0:
                return i
    return len(tokens) - 1


def split_args(tokens, lo, hi):
    """The (start, end) token spans of the top-level comma-separated items in
    tokens[lo:hi] (the span between an opening delimiter and its match)."""
    spans = []
    depth = 0
    start = lo
    for i in range(lo, hi):
        text = tokens[i].text
        if text in "([{":
            depth += 1
        elif text in ")]}":
            depth -= 1
        elif text == "," and depth == 0:
            spans.append((start, i))
            start = i + 1
    if start < hi:
        spans.append((start, hi))
    return [span for span in spans if span[1] > span[0]]


def cfg_test_spans(tokens):
    """The token spans of `#[cfg(test)]`-annotated items (brace matched)."""
    spans = []
    i = 0
    while i < len(tokens) - 1:
        if (
            tokens[i].text == "#"
            and tokens[i + 1].text == "["
            and tokens[i + 2].kind == "id"
            and tokens[i + 2].text == "cfg"
        ):
            attr_close = match_delim(tokens, i + 1)
            attribute = "".join(t.text for t in tokens[i + 2 : attr_close])
            if re.fullmatch(r"cfg\s*\(\s*test\s*\)", attribute):
                brace = attr_close + 1
                while brace < len(tokens) and tokens[brace].text != "{":
                    brace += 1
                if brace < len(tokens):
                    end = match_delim(tokens, brace)
                    spans.append((i, end))
                    i = end
                    continue
        i += 1
    return spans


class File:
    """One parsed source file: tokens, line lookup, test-module spans."""

    def __init__(self, relative, source):
        self.relative = relative
        self.source = source
        self.tokens = lex(source)
        self._starts = [0] + [m.end() for m in re.finditer("\n", source)]
        self.test_spans = cfg_test_spans(self.tokens)

    def line_of(self, offset):
        """The 1-based line containing `offset`."""
        return bisect.bisect_right(self._starts, offset)

    def is_test(self, token_index):
        return any(lo <= token_index < hi for lo, hi in self.test_spans)


def module_of(relative):
    """The module path of a file under src/ (`src/api/routes/mod.rs` -> `crate::api.routes`)."""
    parts = relative[:-3].split("/")
    if parts[-1] == "mod":
        parts = parts[:-1]
    return "::".join(["crate"] + parts[1:])


def collect_consts(files):
    """String `const NAME = "...";` items by name -> (value, file). Two definitions of
    one name with different values poison the name so any use fails loudly."""
    consts = {}
    for relative, file in files.items():
        tokens = file.tokens
        for i, token in enumerate(tokens):
            if token.kind != "id" or token.text != "const" or file.is_test(i):
                continue
            if i + 1 >= len(tokens) or tokens[i + 1].kind != "id":
                continue
            name = tokens[i + 1].text
            j = i + 2
            while j < len(tokens) and tokens[j].text not in ("=", ";", "{"):
                j += 1
            if j < len(tokens) and tokens[j].text == "=" and tokens[j + 1].kind == "str":
                value = tokens[j + 1].value
                if name in consts and consts[name][0] != value:
                    consts[name] = (
                        None,
                        f"conflicting definitions of const {name} in {consts[name][1]} and {relative}",
                    )
                else:
                    consts[name] = (value, relative)
    return consts


DOC_MACROS = ("aster_forge_api_docs_macros", "utoipa")


def collect_doc_paths(files):
    """The (method, path) pairs annotated for OpenAPI, with provenance and parse
    problems for malformed annotations."""
    docs = {}
    problems = []
    for relative, file in files.items():
        tokens = file.tokens
        i = 0
        while i < len(tokens) - 4:
            head = tokens[i : i + 5]
            if (
                head[0].text == "["
                and head[1].kind == "id"
                and head[1].text in DOC_MACROS
                and head[2].text == "::"
                and head[3].text == "path"
                and head[4].text == "("
                and not file.is_test(i)
            ):
                close = match_delim(tokens, i + 4)
                methods = []
                path = line = None
                for lo, hi in split_args(tokens, i + 5, close):
                    arg = tokens[lo]
                    if arg.kind == "id" and lo + 1 < hi and tokens[lo + 1].text == "=":
                        if arg.text == "path" and tokens[lo + 2].kind == "str":
                            path = tokens[lo + 2].value
                            line = file.line_of(tokens[lo + 2].start)
                    elif arg.kind == "id" and lo + 1 < hi and tokens[lo + 1].text == "(":
                        pass  # responses(...), params(...), security(...) and friends
                    elif arg.kind == "id" and arg.text in HTTP_METHODS:
                        methods.append(arg.text.upper())
                    elif arg.kind == "id":
                        problems.append(
                            f"{relative}:{file.line_of(arg.start)}: unrecognized bare argument "
                            f"`{arg.text}` in doc path attribute"
                        )
                at = file.line_of(tokens[i].start)
                if path is not None and methods:
                    for method in methods:
                        docs.setdefault((method, path), []).append((relative, line))
                elif methods:
                    problems.append(f"{relative}:{at}: doc path attribute without `path = \"...\"`")
                elif path is not None:
                    problems.append(f"{relative}:{at}: doc path attribute names no HTTP method")
                i = close
            i += 1
    return docs, problems


def collect_functions(files):
    """Every function defined outside `#[cfg(test)]` in src/api/: module path -> spans
    (open paren, close paren, body open, body close) for the walker to follow."""
    functions = {}
    for relative, file in files.items():
        if not relative.startswith("src/api/"):
            continue
        module = module_of(relative)
        tokens = file.tokens
        for i, token in enumerate(tokens):
            if token.kind != "id" or token.text != "fn" or file.is_test(i):
                continue
            if i + 1 >= len(tokens) or tokens[i + 1].kind != "id":
                continue
            j = i + 2
            if j < len(tokens) and tokens[j].text == "<":  # generics between name and params
                depth = 0
                while j < len(tokens):
                    depth += tokens[j].text == "<"
                    depth -= tokens[j].text == ">" and depth > 0
                    if depth == 0 and tokens[j].text == ">":
                        break
                    j += 1
                j += 1
            if j >= len(tokens) or tokens[j].text != "(":
                continue
            params_close = match_delim(tokens, j)
            k = params_close + 1
            while k < len(tokens) and tokens[k].text not in ("{", ";"):  # `-> RetType`
                k += 1
            if k >= len(tokens) or tokens[k].text != "{":
                continue
            functions[f"{module}::{tokens[i + 1].text}"] = (relative, j, params_close, k, match_delim(tokens, k))
    return functions


Reg = namedtuple("Reg", "method path relative line handler")
"""One registered (method, path) pair; `method` is None for guard-decided builders."""


class Walker:
    """Resolves the registration tree from the root configure function."""

    def __init__(self, files, functions, consts, scope_prefix="/api/"):
        self.files = files
        self.functions = functions
        self.consts = consts
        self.scope_prefix = scope_prefix
        self.registered = {}
        self.problems = []

    def run(self, root_keys):
        for root_key in root_keys:
            if root_key not in self.functions:
                self.problems.append(f"registration root {root_key} not found under src/api/")
                continue
            self.follow(root_key, "", set())

    def follow(self, key, prefix, visiting):
        """Walk one function body as a builder at `prefix`, its first parameter (the
        ServiceConfig) bound to the prefix; returns the body's tail node."""
        if key in visiting:
            return ("unit", None)
        relative, paren_open, params_close, body_open, body_close = self.functions[key]
        file = self.files[relative]
        tokens = file.tokens
        env = {}
        first_param = next(
            (t.text for t in tokens[paren_open + 1 : params_close] if t.kind == "id"), None
        )
        if first_param is not None:
            env[first_param] = ("config", prefix)
        return self.walk_block(
            tokens, body_open + 1, body_close, env, prefix, file, visiting | {key}
        )

    def walk_block(self, tokens, lo, hi, env, prefix, file, visiting):
        """Statement-level walk: bindings, gated variants, and expressions. Returns the
        last evaluated expression (the block's tail value under union semantics)."""
        i = lo
        last = ("unit", None)
        while i < hi:
            token = tokens[i]
            if token.text == "#":  # statement-level attribute (cfg gates and friends)
                i = match_delim(tokens, i + 1) + 1
            elif token.kind == "id" and token.text == "let":
                i = self.walk_let(tokens, i, hi, env, prefix, file, visiting)
            elif token.kind == "id" and token.text in ("if", "match", "while", "for"):
                i = self.walk_control(tokens, i, hi, env, prefix, file, visiting)
            elif token.text == "{":
                inner = match_delim(tokens, i)
                last = self.walk_block(tokens, i + 1, inner, dict(env), prefix, file, visiting)
                i = inner + 1
            else:
                last, i = self.eval_expr(tokens, i, env, prefix, file, visiting)
                i = self.skip_statement_tail(tokens, i, hi)
        return last

    def walk_let(self, tokens, i, hi, env, prefix, file, visiting):
        """`let NAME = expr;` binds NAME (let-else walks the else block too)."""
        name = None
        j = i + 1
        while j < hi and tokens[j].text != "=":
            if tokens[j].kind == "id" and name is None and tokens[j].text != "mut":
                name = tokens[j].text
            j += 1
        if j >= hi:
            return hi
        value, j = self.eval_expr(tokens, j + 1, env, prefix, file, visiting)
        if name is not None:
            env[name] = value
        if j < hi and tokens[j].text == "else":
            brace = j + 1
            while brace < hi and tokens[brace].text != "{":
                brace += 1
            if brace < hi:
                close = match_delim(tokens, brace)
                self.walk_block(tokens, brace + 1, close, dict(env), prefix, file, visiting)
                return close + 1
        return self.skip_statement_tail(tokens, j, hi)

    def walk_control(self, tokens, i, hi, env, prefix, file, visiting):
        """Walk every brace group of an `if`/`match`/loop head (gated variants union)."""
        j = i
        while j < hi and tokens[j].text != "{":
            j += 1
        while j < hi:
            close = match_delim(tokens, j)
            self.walk_block(tokens, j + 1, close, dict(env), prefix, file, visiting)
            j = close + 1
            if j < hi and tokens[j].kind == "id" and tokens[j].text == "else":
                j += 1
                while j < hi and tokens[j].text != "{":
                    j += 1
            else:
                break
        return j

    def skip_statement_tail(self, tokens, i, hi):
        """Consume to the `;` ending a statement (or the `,` of a match arm)."""
        depth = 0
        while i < hi:
            text = tokens[i].text
            if text in "([{":
                depth += 1
            elif text in ")]}":
                if depth == 0:
                    return i
                depth -= 1
            elif text in ";," and depth == 0:
                return i + 1
            i += 1
        return i

    def eval_expr(self, tokens, i, env, prefix, file, visiting):
        """Evaluate one expression: a primary followed by its `.method(...)` chain."""
        node, j = self.eval_primary(tokens, i, env, prefix, file, visiting)
        return self.apply_chain(tokens, j, node, env, prefix, file, visiting)

    def eval_primary(self, tokens, i, env, prefix, file, visiting):
        """The head of an expression. Nodes: ("config"|"scope", prefix), ("resource",
        prefix, token), ("method", name), ("route", method, handler), ("str", value,
        token), ("path", [parts], token), ("unknown", text), ("unit", None)."""
        if i >= len(tokens):
            return (("unit", None), i)
        token = tokens[i]
        if token.text == "(":
            node = ("unit", None)
            for lo, _hi in split_args(tokens, i + 1, match_delim(tokens, i)):
                node, _ = self.eval_expr(tokens, lo, env, prefix, file, visiting)
            close = match_delim(tokens, i)
            return (node, close + 1)
        if token.text == "|":
            return self.eval_closure(tokens, i, env, prefix, file, visiting)
        if token.kind == "str":
            return (("str", token.value, i), i + 1)
        if token.kind == "num":
            return (("unit", None), i + 1)
        if token.kind == "id":
            if token.text == "move":
                return self.eval_primary(tokens, i + 1, env, prefix, file, visiting)
            parts = [token.text]
            j = i + 1
            while j + 1 < len(tokens) and tokens[j].text == "::" and tokens[j + 1].kind == "id":
                parts.append(tokens[j + 1].text)
                j += 2
            if j < len(tokens) and tokens[j].text == "(":
                return self.eval_call(tokens, i, parts, j, env, prefix, file, visiting)
            if len(parts) == 1 and parts[0] in env:
                return (env[parts[0]], j)
            if parts[-1] in self.consts:
                value, origin = self.consts[parts[-1]]
                if value is None:
                    self.problems.append(f"{file.relative}:{file.line_of(token.start)}: {origin}")
                    return (("unit", None), j)
                return (("str", value, i), j)
            return (("path", parts, i), j)
        return (("unit", None), i + 1)

    def eval_closure(self, tokens, i, env, prefix, file, visiting):
        """`|cfg| expr`: parameters bind as config receivers (the only closure kind in
        route registration code)."""
        j = i + 1
        params = []
        while j < len(tokens) and tokens[j].text != "|":
            if tokens[j].kind == "id" and tokens[j].text not in ("mut",):
                params.append(tokens[j].text)
            j += 1
        j += 1
        inner = dict(env)
        for name in params:
            inner[name] = ("config", prefix)
        if j < len(tokens) and tokens[j].text == "{":
            close = match_delim(tokens, j)
            self.walk_block(tokens, j + 1, close, inner, prefix, file, visiting)
            return (("unit", None), close + 1)
        return self.eval_expr(tokens, j, inner, prefix, file, visiting)

    def eval_call(self, tokens, i, parts, paren, env, prefix, file, visiting):
        """A call: scope/resource/method constructors, or a local function to follow."""
        close = match_delim(tokens, paren)
        arg_spans = split_args(tokens, paren + 1, close)
        call_path = "::".join(parts)
        at = file.line_of(tokens[i].start)
        if call_path in ("web::scope", "web::resource"):
            if not arg_spans:
                self.problems.append(f"{file.relative}:{at}: `{call_path}` needs a path argument")
                return (("unit", None), close + 1)
            node, _ = self.eval_expr(tokens, arg_spans[0][0], env, prefix, file, visiting)
            if node[0] != "str":
                self.problems.append(
                    f"{file.relative}:{at}: {call_path} path must be a string literal or path constant"
                )
                return (("unit", None), close + 1)
            joined = self.join(prefix, node[1])
            return (("scope", joined) if call_path == "web::scope" else ("resource", joined, node[2]), close + 1)
        if call_path == "web::route":
            return (("route_builder", None), close + 1)
        if len(parts) == 2 and parts[0] == "web" and parts[1] in HTTP_METHODS:
            return (("method", parts[1].upper()), close + 1)
        key = self.resolve_function(parts, file)
        return ((self.follow(key, prefix, visiting), close + 1) if key else (("unknown", call_path), close + 1))

    def resolve_function(self, parts, file):
        """Resolve a path to a local function key, searching outward from the module."""
        if parts[0] == "crate":
            key = "::".join(["crate"] + parts[1:])
            return key if key in self.functions else None
        module = module_of(file.relative).split("::")
        for depth in range(len(module), 0, -1):
            key = "::".join(module[:depth] + parts)
            if key in self.functions:
                return key
        return None

    @staticmethod
    def join(prefix, part):
        """Actix nesting: a scope prefix joined with a relative path."""
        if prefix == "":
            return part
        if part == "":
            return prefix
        if part == "/":
            return prefix + "/"
        return prefix.rstrip("/") + "/" + part.lstrip("/")

    def apply_chain(self, tokens, i, receiver, env, prefix, file, visiting):
        """Apply `.method(args)` chains to `receiver` until the expression ends."""
        node = receiver
        j = i
        while (
            j + 2 < len(tokens)
            and tokens[j].text == "."
            and tokens[j + 1].kind == "id"
            and tokens[j + 2].text == "("
        ):
            close = match_delim(tokens, j + 2)
            node, j = self.apply_method(
                tokens, j, tokens[j + 1].text, split_args(tokens, j + 3, close), close, node, env, file, visiting
            )
        return (node, j)

    def apply_method(self, tokens, j, method, arg_spans, close, node, env, file, visiting):
        """One `.method(args)` application on `node`; returns (new node, next index)."""
        kind = node[0]
        prefix = node[1] if kind in ("config", "scope", "resource") else None
        at = file.line_of(tokens[j].start)

        def arg_expr(index):
            lo, _hi = arg_spans[index]
            return self.eval_expr(tokens, lo, env, prefix or "", file, visiting)

        def record_route(builder, path, path_token, where):
            """Resolve the route builder of `.route(P, B)` (or `.route(B)` on a
            resource) and record the pair; an unrecognizable builder is an error."""
            reg_method, handler = self.route_builder(builder)
            if reg_method is None and builder[0] not in ("route", "method"):
                self.problems.append(f"{file.relative}:{at}: unrecognized route builder {where}")
                return
            if path is not None:
                registration = Reg(
                    reg_method, path, file.relative, file.line_of(tokens[path_token].start), handler
                )
                self.registered.setdefault((reg_method, path), []).append(registration)

        def handler_text(index):
            lo, hi = arg_spans[index]
            return " ".join(t.text for t in tokens[lo:hi])

        if kind in ("config", "scope"):
            if method == "route":
                (path_node, _) = arg_expr(0)
                if path_node[0] == "str":
                    builder, _ = arg_expr(1)
                    record_route(
                        builder, self.join(prefix, path_node[1]), path_node[2], f"in `.route({path_node[1]}, ...)`"
                    )
                else:
                    self.problems.append(
                        f"{file.relative}:{at}: route path must be a string literal or path constant"
                    )
            elif method == "service":
                if arg_spans:
                    (service_node, _) = arg_expr(0)
                    self.descend(tokens, j, service_node, prefix, file)
            elif method == "configure":
                if arg_spans:
                    (configuree, _) = arg_expr(0)
                    if configuree[0] == "path":
                        key = self.resolve_function(configuree[1], file)
                        if key is None:
                            self.problems.append(
                                f"{file.relative}:{at}: `.configure` target "
                                f"{'::'.join(configuree[1])} is not a local function"
                            )
                        else:
                            self.follow(key, prefix, visiting)
                    elif configuree[0] not in ("unit", "config", "scope", "resource"):
                        self.problems.append(
                            f"{file.relative}:{at}: unrecognized `.configure` target `{configuree[0]}`"
                        )
            elif method not in NO_ROUTE_METHODS:
                self.problems.append(
                    f"{file.relative}:{at}: unrecognized `.{method}(...)` on a scope or service "
                    "config; the walker cannot track what it registers"
                )
        elif kind == "resource":
            if method == "route":
                if arg_spans:
                    (builder, _) = arg_expr(0)
                    record_route(builder, prefix, node[2], f"on resource {prefix}")
            elif method not in NO_ROUTE_METHODS:
                self.problems.append(
                    f"{file.relative}:{at}: unrecognized `.{method}(...)` on web::resource {prefix}"
                )
        elif kind in ("method", "route_builder"):
            if method == "to":
                return (("route", node[1], handler_text(0)), close + 1)
            if method in ("guard", "wrap"):
                return (node, close + 1)
            return (("unknown", f"{kind}.{method}"), close + 1)
        # receivers that are paths/unknowns swallow the call without effects
        return (node, close + 1)

    def route_builder(self, builder):
        """The (method, handler) a route builder expression names, if any."""
        if builder[0] == "route":
            return builder[1], builder[2]
        if builder[0] == "method":
            return builder[1], "?"
        return None, None

    def descend(self, tokens, j, service_node, prefix, file):
        """A `.service(expr)` argument that resolved to nothing itself."""
        if service_node[0] in ("scope", "resource", "unit"):
            return  # subtree already walked during argument evaluation
        if service_node[0] == "unknown" and (prefix or "").startswith(self.scope_prefix):
            self.problems.append(
                f"{file.relative}:{file.line_of(tokens[j].start)}: unrecognized service expression "
                f"`{service_node[1]}(...)` under in-scope prefix {prefix or '/'}; the walker "
                "cannot track what it registers"
            )


def compare(docs, registered, allow):
    """The drift problems in both directions, plus stale and duplicate entries."""
    problems = []
    for (method, path), sites in sorted(docs.items()):
        if not path.startswith("/api/"):
            continue
        if len(sites) > 1:
            listed = ", ".join(f"{rel}:{line}" for rel, line in sites)
            problems.append(f"doc path {method} {path} is annotated more than once: {listed}")
        if (method, path) not in registered:
            relative, line = sites[0]
            problems.append(
                f"{relative}:{line}: doc path {method} {path} has no matching actix-web registration"
            )
    key = lambda item: (item[0][0] or "", item[0][1])
    for (method, path), sites in sorted(registered.items(), key=key):
        if not path.startswith("/api/"):
            continue
        if len(sites) > 1:
            listed = ", ".join(f"{r.relative}:{r.line}" for r in sites)
            problems.append(f"{method} {path} is registered more than once: {listed}")
        if (method, path) in docs or (method, path) in allow:
            continue
        site = sites[0]
        problems.append(
            f"{site.relative}:{site.line}: registered {method} {path} (handler {site.handler}) "
            "has no doc path annotation"
        )
    for (method, path), reason in sorted(allow.items()):
        if (method, path) not in registered:
            problems.append(
                f"stale ALLOW_UNDOCUMENTED entry for {method} {path}: no such registration; "
                f"drop the entry ({reason})"
            )
    return problems




ROOTS = (
    "crate::api::primary::configure_primary",
    "crate::api::follower::configure_follower",
)
TEST_DIR_NAMES = frozenset({"tests", "test_support"})
TEST_FILE_NAMES = frozenset({"tests.rs", "test_support.rs"})


def is_test_file(relative):
    """True when the whole file is test-only code by repository convention."""
    parts = pathlib.PurePosixPath(relative).parts
    if not parts:
        return False
    name = parts[-1]
    if name in TEST_FILE_NAMES or name.endswith("_tests.rs"):
        return True
    return any(part in TEST_DIR_NAMES for part in parts[:-1])


def repo_sources(root):
    """Every tracked or untracked non-ignored `.rs` file under src/ and its text."""
    listed = subprocess.run(
        [
            "git",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "src",
        ],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.split("\0")
    sources = {}
    for name in sorted(filter(None, listed)):
        path = root / name
        if name.startswith("src/") and name.endswith(".rs") and path.is_file():
            sources[name] = path.read_text(encoding="utf-8", errors="replace")
    return sources


def analyze(sources, scope_prefix="/api/", allow=ALLOW_UNDOCUMENTED):
    """The full check over a {relative path: text} map of src/ files."""
    files = {
        relative: File(relative, text)
        for relative, text in sources.items()
        if not is_test_file(relative)
    }
    docs, problems = collect_doc_paths(files)
    consts = collect_consts(files)
    functions = collect_functions(files)
    walker = Walker(files, functions, consts, scope_prefix)
    walker.run(ROOTS)
    problems.extend(walker.problems)
    registered = walker.registered
    problems.extend(compare(docs, registered, allow))
    return sorted(problems), docs, registered


def parse_root(argv):
    """The repository root from `--root <path>`, or the script's own repo.

    A bare `--root` without a path is a usage error: the caller named a tree
    explicitly, and scanning the script's checkout instead would repeat the
    wrong-tree failure mode the flag exists to prevent.
    """
    for index, argument in enumerate(argv):
        if argument == "--root":
            if index + 1 < len(argv):
                return pathlib.Path(argv[index + 1]).resolve()
            raise SystemExit("usage: --root <repository> (a path must follow --root)")
    return pathlib.Path(__file__).resolve().parents[2]


def main(argv=None):
    arguments = argv if argv is not None else sys.argv[1:]
    if "--self-test" in arguments:
        print("use test_check_route_doc_paths.py for self-tests", file=sys.stderr)
        return 2
    root = parse_root(arguments)
    problems, docs, registered = analyze(repo_sources(root))
    for problem in problems:
        print(f"error: {problem}", file=sys.stderr)
    if problems:
        print(f"{len(problems)} route/doc path problem(s)", file=sys.stderr)
        return 1
    in_scope = "/api/"
    print(
        f"route doc paths: every registration and annotation agree "
        f"({sum(1 for m, p in docs if p.startswith(in_scope))} annotated, "
        f"{sum(1 for m, p in registered if p.startswith(in_scope))} registered under /api/)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
