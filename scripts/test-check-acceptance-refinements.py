#!/usr/bin/env python3
"""Failure controls for production source capture and declaration refinement."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[1]


def load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / filename)
    result = importlib.util.module_from_spec(spec)
    sys.modules[name] = result
    spec.loader.exec_module(result)
    return result


CHECKER = load("production_refinement_checker_tests", "check-acceptance-refinements.py")
SOURCE = CHECKER.SOURCE


class SourceLexerTests(unittest.TestCase):
    """Indexed matching preserves exact literal boundaries and source spans."""

    def assert_values_and_spans(self, source: str, values: list[str]):
        expected = []
        cursor = 0
        for value in values:
            begin = source.index(value, cursor)
            cursor = begin + len(value)
            expected.append((value, begin, cursor))
        self.assertEqual([tuple(token) for token in SOURCE.tokens(source)], expected)

    def test_each_regex_uses_absolute_end_at_nonzero_positions(self):
        source = 'pre r#"raw"# \'a\' \'life 12u8 post'
        self.assertEqual([tuple(token) for token in SOURCE.tokens(source)], [
            ("pre", 0, 3), ('r#"raw"#', 4, 12), ("'a'", 13, 16),
            ("'life", 17, 22), ("12u8", 23, 27), ("post", 28, 32)])

    def test_unicode_spans_are_original_character_offsets(self):
        source = "λ \u2003'a' r\"é\" z"
        self.assertEqual([tuple(token) for token in SOURCE.tokens(source)], [
            ("λ", 0, 1), ("'a'", 3, 6), ('r"é"', 7, 11), ("z", 12, 13)])

    def test_comments_and_escaped_literals_do_not_expose_delimiters(self):
        literal = r'"// text /* \" ]"'
        raw = r'br##"/* // \" }"##'
        source = "before /* first /* nested */ { } */ " + literal + " // ignored\r\n" + raw + " after"
        self.assert_values_and_spans(source, ["before", literal, raw, "after"])

    def test_raw_prefixes_and_exact_hash_terminators(self):
        for prefix in ("r", "br", "cr"):
            for hashes in ("", "###"):
                body = "/* [ ] // é" if not hashes else 'short "## does not end'
                literal = prefix + hashes + '"' + body + '"' + hashes
                source = "before " + literal + "; after"
                with self.subTest(prefix=prefix, hashes=hashes):
                    self.assert_values_and_spans(source, ["before", literal, ";", "after"])

    def test_character_priority_lifetimes_and_existing_prefix_subset(self):
        source = r'''before 'a' 'static '\n' b'7' c"text" 0xff_u8 r#name'''
        self.assert_values_and_spans(source, ["before", "'a'", "'static", r"'\n'", "b", "'7'",
            "c", '"text"', "0xff_u8", "r", "#", "name"])

    def test_malformed_literals_keep_exact_refusal_messages(self):
        for source, message in (
            ("before /* open", "unterminated block comment"),
            ('before r##"open"#', "unterminated raw string"),
            ('before br#"open', "unterminated raw string"),
            ('before cr"open', "unterminated raw string"),
            ('before "open\\', "unterminated string"),
            ("before '", "unsupported character literal"),
            (r"before '\u{41}'", "unsupported character literal"),
            ("before '\\\n'", "unsupported character literal"),
            ("before 'λ", "unsupported character literal"),
        ):
            with self.subTest(source=source):
                with self.assertRaises(SOURCE.SourceRefusal) as failure:
                    SOURCE.tokens(source)
                self.assertEqual(str(failure.exception), message)


class SourceCaptureTests(unittest.TestCase):
    """Mistaken source/representation selection cannot become proof evidence."""

    def snapshots(self) -> dict[str, bytes]:
        return {"crates/sail-api/src/" + name + ".rs":
            (ROOT / "crates/sail-api/src" / (name + ".rs")).read_bytes()
            for name in ("output", "project")}

    def test_real_stencil_preserves_actual_authority_fields(self):
        files, inventory = SOURCE.api_stencils(self.snapshots())
        self.assertIn(b"pub command: Vec < String >,", files["output.rs"])
        report = next(item for item in inventory["output"]["declarations"] if item["name"] == "Report")
        self.assertIn("diagnostics", report["fields"])
        self.assertNotIn(b"pub diagnostics:", files["output.rs"])
        self.assertIn("source_sha256", inventory["output"])

    def test_nested_or_literal_declaration_cannot_replace_top_level_type(self):
        for source in (
            'const TEXT: &str = "pub struct Report { pub field: bool }";',
            "mod hidden { pub struct Report { pub field: bool } }",
            "macro_rules! hidden { () => { pub struct Report { pub field: bool } } }",
        ):
            with self.subTest(source=source), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.record(source, "Report", "struct")

    def test_conditional_declaration_and_field_refuse(self):
        for source in (
            "#[cfg(not(sail_verus))] pub struct Report { pub field: bool }",
            "pub struct Report { #[cfg(not(sail_verus))] pub field: bool }",
            'pub struct Report { #[cfg_attr(sail_verus, some_attr)] pub field: bool }',
        ):
            with self.subTest(source=source), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.record(source, "Report", "struct")

    def test_custom_derive_cannot_inject_hidden_type_bindings(self):
        for derive in ("arbitrary::InjectBindings", "InjectBindings", "Debug, arbitrary::Copy"):
            source = "#[derive(" + derive + ")] pub struct Report { pub field: bool }"
            with self.subTest(derive=derive), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.record(source, "Report", "struct")

    def test_unknown_derive_on_unselected_type_also_refuses(self):
        snapshots = self.snapshots()
        key = "crates/sail-api/src/output.rs"
        snapshots[key] += b"\n#[derive(custom::Inject)] pub struct Unused {}\n"
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.api_stencils(snapshots)

    def test_variant_shape_and_conditional_variant_refuse(self):
        for source in (
            "pub enum Verdict { Good, Other(u8), }",
            "pub enum Verdict { Good, #[cfg(sail_verus)] Other, }",
            "pub enum Verdict { Good = 4, }",
        ):
            with self.subTest(source=source), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.record(source, "Verdict", "enum")

    def test_import_alias_and_primitive_shadowing_refuse(self):
        for addition in (b"use hidden::Vec;\n", b"type Vec<T> = hidden::Vec<T>;\n",
                b"pub struct String {}\n", b"inject_types!();\n"):
            snapshots = self.snapshots()
            key = "crates/sail-api/src/output.rs"
            snapshots[key] = addition + snapshots[key]
            with self.subTest(addition=addition), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.api_stencils(snapshots)

    def test_unread_field_change_still_requires_representation_review(self):
        snapshots = self.snapshots()
        _, expected = SOURCE.api_stencils(snapshots)
        key = "crates/sail-api/src/output.rs"
        snapshots[key] = snapshots[key].replace(b"pub sail_version: String,", b"pub sail_version: Option<String>,")
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.api_stencils(snapshots, expected)

    def test_syntax_runtime_branch_cannot_differ_from_reviewed_erasure(self):
        original = (ROOT / CHECKER.SYNTAX).read_bytes()
        CHECKER.compiled_subset(CHECKER.SYNTAX, original)
        changed = original.replace(b"-> $return_type $(where $($bounds)*)? $body", b"-> $return_type $(where $($bounds)*)? { true }")
        self.assertNotEqual(changed, original)
        with self.assertRaises(CHECKER.Refusal):
            CHECKER.compiled_subset(CHECKER.SYNTAX, changed)

    def assembly_snapshots(self) -> dict[str, bytes]:
        """Capture the assembly inputs used by the manifest refusal controls."""
        paths = ["Cargo.toml", "Cargo.lock", "crates/sail-acceptance/Cargo.toml", "crates/sail-acceptance/src/lib.rs",
            "crates/sail-acceptance/src/query.rs", "crates/sail-acceptance/src/inputs.rs",
            "crates/sail-api/src/acceptance.rs", "crates/sail-api/src/lib.rs",
            "crates/sail-acceptance/src/query_split.rs", "crates/sail-acceptance/src/query_lex.rs", CHECKER.HOLDING_CORE]
        paths += ["crates/" + name + "/Cargo.toml" for name in
            ("sail-api", "sail-cache", "sail-shim", "sail-verus", "sail-daemon", "sail-smtlib", "sail-session", "sail-key")]
        paths += [str(path.relative_to(ROOT)) for path in (ROOT / "crates/sail-acceptance/src").glob("cache_*.rs")]
        paths += ["crates/sail-acceptance/src/" + name + ".rs" for name in
            ("query_raw", "key_prefix", "query_prefix", "query_delivery")]
        return {path: (ROOT / path).read_bytes() for path in paths}

    def test_cargo_paths_and_private_token_fields_cannot_change_without_review(self):
        snapshots = self.assembly_snapshots()
        CHECKER.validate_assembly(snapshots)
        version = CHECKER.tomllib.loads(snapshots["Cargo.toml"].decode())["workspace"]["package"]["version"]
        def dependency(name):
            return f'{name} = {{ path = "crates/{name}", version = "={version}" }}'.encode()
        for path, before, after in (
            ("crates/sail-acceptance/Cargo.toml", b"[lints]", b'[lib]\npath="../../elsewhere.rs"\n\n[lints]'),
            ("crates/sail-api/Cargo.toml", b"[lints]", b'[lib]\npath="alternate.rs"\n\n[lints]'),
            ("crates/sail-key/Cargo.toml", b"[lints]", b'[lib]\npath="alternate.rs"\n\n[lints]'),
            ("crates/sail-key/Cargo.toml", b'name = "sail-key"', b'name = "sail-key"\nbuild = "outside.rs"'),
            ("Cargo.toml", dependency("sail-api"), dependency("sail-api").replace(b"crates/", b"alternate/")),
            ("Cargo.toml", dependency("sail-api"), dependency("sail-api").replace(b" }", b", default-features = false }")),
            ("Cargo.toml", dependency("sail-daemon"), dependency("sail-daemon").replace(b"crates/", b"alternate/")),
            ("Cargo.toml", dependency("sail-daemon"), dependency("sail-daemon").replace(b" }", b", default-features = false }")),
            ("Cargo.toml", dependency("sail-daemon"), dependency("sail-daemon").replace(b" }", b', features = ["x"] }')),
            ("Cargo.toml", dependency("sail-daemon"), b'sail-daemon = { git = "https://example.invalid/sail" }'),
            ("Cargo.toml", b'[workspace]', b'[replace]\n"sail-acceptance:0.1.0" = { path = "alternate" }\n[workspace]'),
            ("crates/sail-acceptance/src/lib.rs", b"pub mod authority;", b'#[path="hidden.rs"] pub mod authority;'),
            ("crates/sail-api/src/acceptance.rs", b"report: &'a Report,", b"pub report: &'a Report,"),
            ("crates/sail-api/src/acceptance.rs", b"pub struct CompleteReport", b"#[derive(Default)] pub struct CompleteReport"),
            ("crates/sail-session/Cargo.toml", b"sail-smtlib.workspace = true", b'sail-smtlib = { path = "../alternate" }'),
            (CHECKER.HOLDING_CORE, b"payload: Option<Payload>,", b"pub payload: Option<Payload>,"),
            (CHECKER.HOLDING_CORE, b"pub struct Holding", b"#[derive(Default)] pub struct Holding"),
        ):
            candidate = dict(snapshots)
            self.assertIn(before, candidate[path])
            candidate[path] = candidate[path].replace(before, after, 1)
            with self.subTest(path=path, after=after), self.assertRaises(CHECKER.Refusal):
                CHECKER.validate_assembly(candidate)

    def test_publication_metadata_requires_the_exact_reviewed_shape(self):
        snapshots = self.assembly_snapshots()
        CHECKER.validate_assembly(snapshots)
        for name in ("sail-acceptance", "sail-api", "sail-key"):
            path = "crates/" + name + "/Cargo.toml"
            for before, after in (
                (b'publish = ["crates-io"]', b'publish.workspace = true'),
                (b'publish = ["crates-io"]', b'publish = ["other-registry"]'),
                (b'publish = ["crates-io"]', b'publish = ["crates-io", "other-registry"]'),
                (b'readme = "README.md"', b'readme = "../README.md"'),
                (b'readme = "README.md"\n', b''),
                (b'homepage = "https://github.com/jeffreykentjr/sail"', b'homepage = "https://example.invalid/sail"'),
                (b'homepage = "https://github.com/jeffreykentjr/sail"\n', b''),
                (b'[lints]', b'[package.metadata]\nunchecked = true\n\n[lints]'),
                (b'license.workspace = true', b'license.workspace = true\nkeywords = ["unreviewed"]'),
            ):
                candidate = dict(snapshots)
                self.assertIn(before, candidate[path])
                candidate[path] = candidate[path].replace(before, after, 1)
                with self.subTest(package=name, after=after), self.assertRaises(CHECKER.Refusal):
                    CHECKER.validate_assembly(candidate)

    def test_protected_dependency_versions_must_match_the_workspace_exactly(self):
        snapshots = self.assembly_snapshots()
        version = CHECKER.tomllib.loads(snapshots["Cargo.toml"].decode())["workspace"]["package"]["version"]
        for name in ("sail-acceptance", "sail-api", "sail-cache", "sail-shim", "sail-verus", "sail-daemon", "sail-smtlib", "sail-session", "sail-key"):
            before = f'{name} = {{ path = "crates/{name}", version = "={version}" }}'.encode()
            for after in (
                f'{name} = {{ path = "crates/{name}" }}'.encode(),
                before.replace(f'"={version}"'.encode(), f'"{version}"'.encode()),
                before.replace(f'"={version}"'.encode(), b'"=9.9.9"'),
                before.replace(b' }', b', registry = "other-registry" }'),
            ):
                candidate = dict(snapshots)
                self.assertIn(before, candidate["Cargo.toml"])
                candidate["Cargo.toml"] = candidate["Cargo.toml"].replace(before, after, 1)
                with self.subTest(package=name, after=after), self.assertRaisesRegex(CHECKER.Refusal, "protected dependency"):
                    CHECKER.validate_assembly(candidate)

    def test_pending_parser_cannot_authorize_any_normal_qualification(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        parser = dict(next(entry for entry in manifest["components"] if entry["id"] == "parser"))
        parser.update(discovery_pending=True, verified=None, functions=[])
        with self.assertRaisesRegex(CHECKER.Refusal, "Stock discovery pending"):
            CHECKER.require_discovered([parser])

    def test_pending_command_blocks_normal_qualification_with_discovered_siblings(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        command = dict(next(entry for entry in manifest["components"] if entry["id"] == "command"))
        command.update(discovery_pending=True, verified=None, functions=[])
        sibling = {"id": "inputs", "verified": 59, "functions": ["check_inputs::example"]}
        with self.assertRaisesRegex(CHECKER.Refusal, "Stock discovery pending"):
            CHECKER.require_discovered([sibling, command])

    def test_key_stencil_retains_all_actual_solver_fields_and_optin_payload(self):
        native = (ROOT / CHECKER.KEY_NATIVE).read_bytes()
        stencil, inventory = SOURCE.key_stencil({CHECKER.KEY_NATIVE: native})
        self.assertIn(b"pub binary_sha256: [ u8 ; 32 ],", stencil)
        self.assertIn(b"OptIn(String)", stencil)
        self.assertEqual(inventory["declarations"][1]["tuple_fields"], {"OptIn": ["String"]})
        for before, after in [(b"OptIn(String)", b"OptIn(Vec<u8>)"),
                              (b"pub platform: String,", b"pub platform: Vec<u8>,")]:
            with self.subTest(before=before), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.key_stencil({CHECKER.KEY_NATIVE: native.replace(before, after)})
        # General API enum capture remains closed to unrequested payloads.
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "unreviewed enum payload"):
            SOURCE.record(native.decode(), "Mode", "enum")

    def test_prefix_root_uses_full_frozen_bodies_and_real_type_projection(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        entry = next(e for e in manifest["components"] if e["id"] == "prefix")
        snapshots = {path: (ROOT / path).read_bytes() for path in entry["dependencies"]}
        _, driver, files = CHECKER.captured_driver(entry, snapshots)
        self.assertIn(b"pub use key_types::{Mode, SolverIdentity};", driver)
        self.assertEqual(files["prefix_factory.rs"], snapshots[CHECKER.KEY_FACTORY])
        self.assertEqual(files["core_query_lex.rs"], snapshots["crates/sail-acceptance/src/query_lex.rs"])
        self.assertEqual(files["core_query_delivery.rs"], snapshots["crates/sail-acceptance/src/query_delivery.rs"])
        self.assertNotIn("cached.rs", files)
        roles = CHECKER.source_roles(entry)
        self.assertIn(CHECKER.KEY_NATIVE, roles["declaration_projections"])
        self.assertNotIn(CHECKER.KEY_NATIVE, roles["checked_source"])
        self.assertIn(CHECKER.KEY_NATIVE, roles["reviewed_native_prefix"])
        pending = dict(entry, discovery_pending=True, verified=None, functions=[])
        with self.assertRaisesRegex(CHECKER.Refusal, "Stock discovery pending"):
            CHECKER.require_discovered([pending])

    def test_prefix_native_adapters_cannot_change_without_review(self):
        for path in CHECKER.PREFIX_NATIVE_SHA256:
            source = (ROOT / path).read_bytes()
            CHECKER.compiled_subset(path, source)
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "native prefix/hash/delivery"):
                CHECKER.compiled_subset(path, source + b"\n// changed native adapter\n")

    def test_prefix_host_contracts_and_script_envelopes_are_closed(self):
        for path in CHECKER.PREFIX_HOST_TRAITS:
            source = (ROOT / path).read_bytes()
            CHECKER.compiled_subset(path, source)
            changed = source.replace(b"spec fn", b"spec /* changed token */ fn", 1)
            # Comments are immaterial; a real contract-token edit must refuse.
            CHECKER.compiled_subset(path, changed)
            trait = CHECKER.PREFIX_HOST_TRAITS[path][0].encode()
            changed = source.replace(b"pub trait " + trait, b"pub trait Changed" + trait, 1)
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "host contract changed"):
                CHECKER.compiled_subset(path, changed)
            script_name = CHECKER.PREFIX_SCRIPT_IMPLS[path][0].encode()
            declaration = source.index(b"pub struct " + script_name)
            envelope = source.rfind(b"sail_code! {", 0, declaration)
            self.assertGreaterEqual(envelope, 0)
            erased = source[:envelope] + source[envelope:].replace(b"sail_code! {", b"sail_spec! {", 1)
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "script implementation outside"):
                CHECKER.compiled_subset(path, erased)

    def test_persistence_host_contract_cannot_be_replaced(self):
        source = (ROOT / CHECKER.WRITE_CORE).read_bytes()
        CHECKER.compiled_subset(CHECKER.WRITE_CORE, source)
        changed = source.replace(b"Self::position(&handle) == 0", b"Self::position(&handle) >= 0")
        self.assertNotEqual(source, changed)
        with self.assertRaisesRegex(CHECKER.Refusal, "host contract changed"):
            CHECKER.compiled_subset(CHECKER.WRITE_CORE, changed)

    def test_persistence_script_must_remain_inside_stock_envelope(self):
        source = (ROOT / CHECKER.WRITE_CORE).read_text()
        stream = SOURCE.tokens(source)
        start = next(i for i, token in enumerate(stream[:-1])
            if token.value == "impl" and stream[i + 1].value == "PersistenceHost")
        body = next(i for i in range(start, len(stream)) if stream[i].value == "{")
        end = SOURCE.closing(stream, body)
        begin, finish = stream[start].begin, stream[end].end
        moved = source[:begin] + source[finish:] + "\n" + source[begin:finish]
        with self.assertRaisesRegex(CHECKER.Refusal, "outside checked envelope"):
            CHECKER.compiled_subset(CHECKER.WRITE_CORE, moved.encode())

    def test_persistence_script_cannot_hide_an_alternate_implementation(self):
        source = (ROOT / CHECKER.WRITE_CORE).read_bytes()
        changed = source.replace(b"let failed = self.fail_at == 5;", b"let failed = false;")
        self.assertNotEqual(source, changed)
        with self.assertRaisesRegex(CHECKER.Refusal, "script implementation changed"):
            CHECKER.compiled_subset(CHECKER.WRITE_CORE, changed)

    def test_persistence_native_operations_are_bound_but_not_proved(self):
        manifest = json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        entry = next(e for e in manifest["components"] if e["id"] == "persistence")
        roles = CHECKER.source_roles(entry)
        self.assertIn(CHECKER.WRITE_CORE, roles["checked_source"])
        self.assertIn(CHECKER.HOST_SYNTAX, roles["reviewed_syntax"])
        for path in CHECKER.WRITE_NATIVE_SHA256:
            self.assertNotIn(path, roles["checked_source"])
            self.assertIn(path, roles["reviewed_native_persistence"])
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "native persistence"):
                CHECKER.compiled_subset(path, (ROOT / path).read_bytes() + b"\n// drift\n")
        with self.assertRaisesRegex(CHECKER.Refusal, "host trait erasure"):
            CHECKER.compiled_subset(CHECKER.HOST_SYNTAX,
                (ROOT / CHECKER.HOST_SYNTAX).read_bytes() + b"\n// drift\n")
        for path in (CHECKER.WRITE_CORE, "crates/sail-acceptance/src/cache_record.rs"):
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "import bindings changed"):
                CHECKER.compiled_subset(path, (ROOT / path).read_bytes() + b"\nuse std::ptr::*;\n")

    def test_persistence_controls_keep_the_original_fault_effects(self):
        manifest = json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        entry = next(e for e in manifest["components"] if e["id"] == "persistence")
        self.assertEqual(len(entry["negative_controls"]), 9)
        for control in entry["negative_controls"]:
            source = (ROOT / control["source"]).read_text()
            with self.subTest(control=control["name"]):
                SOURCE.runtime_mutation(source, control["before"], control["after"])
                CHECKER.compiled_subset(control["source"],
                    source.replace(control["before"], control["after"]).encode())

    def test_pending_persistence_cannot_authorize_normal_qualification(self):
        manifest = json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        entry = dict(next(e for e in manifest["components"] if e["id"] == "persistence"))
        entry.update(discovery_pending=True, verified=None, functions=[])
        with self.assertRaisesRegex(CHECKER.Refusal, "Stock discovery pending"):
            CHECKER.require_discovered([entry])

    def test_command_source_and_native_session_delegate_have_distinct_roles(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        command = next(entry for entry in manifest["components"] if entry["id"] == "command")
        snapshots = {path: (ROOT / path).read_bytes() for path in command["dependencies"]}
        _, _, files = CHECKER.captured_driver(command, snapshots)
        for name in ("query_command", "query_policy", "query_lex"):
            self.assertEqual(files["core_" + name + ".rs"], snapshots["crates/sail-acceptance/src/" + name + ".rs"])
        roles = CHECKER.source_roles(command)
        for path in CHECKER.COMMAND_NATIVE_SHA256:
            self.assertNotIn(path, roles["checked_source"])
            self.assertIn(path, roles["reviewed_native_command"])
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "native (parser|command)"):
                CHECKER.compiled_subset(path, snapshots[path] + b"\n// unreviewed drift\n")
        session = "crates/sail-session/src/lib.rs"
        before = b"self.option(b\":print-success\")"
        self.assertIn(before, snapshots[session])
        with self.assertRaisesRegex(CHECKER.Refusal, "native command"):
            CHECKER.compiled_subset(session, snapshots[session].replace(before, b"self.option(b\":other\")"))

    def test_command_controls_retain_all_executable_and_proof_boundaries(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        entry = next(entry for entry in manifest["components"] if entry["id"] == "command")
        self.assertEqual(len(entry["negative_controls"]), 29)
        for control in entry["negative_controls"]:
            source = (ROOT / control["source"]).read_text()
            with self.subTest(control=control["name"]):
                SOURCE.runtime_mutation(source, control["before"], control["after"])
                CHECKER.compiled_subset(control["source"], source.replace(control["before"], control["after"]).encode())

    def test_parser_split_controls_preserve_original_combined_faults(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        parser = next(entry for entry in manifest["components"] if entry["id"] == "parser")
        controls = {control["name"]: control for control in parser["negative_controls"]}
        reference = CHECKER.json.loads((ROOT / "proofs/refinement/parser-control-decompositions.json").read_bytes())
        self.assertEqual(reference["schema"], "sail-parser-combined-control-decomposition-v1")
        self.assertEqual(len(reference["pairs"]), 3)
        self.assertEqual(len(controls), 54)
        for pair in reference["pairs"]:
            combined = pair["combined"]
            original = combined["before"]
            source = (ROOT / combined["source"]).read_text()
            self.assertEqual(source.count(original), 1)
            self.assertEqual(pair["parts"][0], combined["name"])
            self.assertEqual(len(pair["parts"]), 2)
            self.assertEqual(len(pair["edits"]), 2)
            for name, edit in zip(pair["parts"], pair["edits"], strict=True):
                part = controls[name]
                self.assertEqual(part["source"], combined["source"])
                self.assertEqual(part["before"], original)
                self.assertEqual(original.count(edit["before"]), 1)
                self.assertEqual(part["after"], original.replace(edit["before"], edit["after"], 1))
                # This preserves each complete signature, loop contract and
                # erased proof group in its original executable body/interval.
                SOURCE.runtime_mutation(source, original, part["after"])
            for edits in (pair["edits"], list(reversed(pair["edits"]))):
                composed = original
                for edit in edits:
                    self.assertEqual(composed.count(edit["before"]), 1)
                    composed = composed.replace(edit["before"], edit["after"], 1)
                self.assertEqual(composed, combined["after"])
            with self.assertRaisesRegex(SOURCE.SourceRefusal, "runtime intervals on both sides"):
                SOURCE.runtime_mutation(source, original, combined["after"])

    def test_parser_native_callers_and_original_must_use_are_bound(self):
        manifest = CHECKER.json.loads((ROOT / CHECKER.MANIFEST).read_bytes())
        paths = {path for entry in manifest["components"] for path in entry["dependencies"]}
        paths.update(["Cargo.toml", "crates/sail-acceptance/src/lib.rs", "crates/sail-api/src/lib.rs",
            "crates/sail-acceptance/Cargo.toml"])
        paths.update("crates/" + name + "/Cargo.toml" for name in
            ("sail-api", "sail-cache", "sail-shim", "sail-verus", "sail-daemon", "sail-smtlib", "sail-key"))
        snapshots = {path: (ROOT / path).read_bytes() for path in paths}
        CHECKER.validate_assembly(snapshots)
        changed_lock = dict(snapshots)
        lock_edge = b' "proptest",\n "sail-acceptance",\n]'
        self.assertIn(lock_edge, changed_lock["Cargo.lock"])
        # Only the parser package is selected; unrelated package locks stay intact.
        marker = b'name = "sail-smtlib"'
        left, right = changed_lock["Cargo.lock"].split(marker, 1)
        changed_lock["Cargo.lock"] = left + marker + right.replace(b' "sail-acceptance",\n', b'', 1)
        with self.assertRaisesRegex(CHECKER.Refusal, "dependency lock"):
            CHECKER.validate_assembly(changed_lock)
        parser = next(entry for entry in manifest["components"] if entry["id"] == "parser")
        _, _, files = CHECKER.captured_driver(parser, snapshots)
        self.assertEqual(files["core_query_lex.rs"], snapshots["crates/sail-acceptance/src/query_lex.rs"])
        self.assertEqual(files["core_query_split.rs"], snapshots["crates/sail-acceptance/src/query_split.rs"])
        self.assertEqual(files["core_parser_grammar.rs"], snapshots["crates/sail-acceptance/src/parser_grammar.rs"])
        self.assertFalse(any(path in files for path in CHECKER.PARSER_NATIVE_SHA256))
        for path in CHECKER.PARSER_NATIVE_SHA256:
            with self.subTest(path=path), self.assertRaisesRegex(CHECKER.Refusal, "native parser"):
                CHECKER.compiled_subset(path, snapshots[path] + b"\n// drift\n")
        path = "crates/sail-acceptance/src/query_lex.rs"
        before = b"#[must_use]\n            pub fn text<'a>"
        self.assertEqual(snapshots[path].count(before), 1)
        for fake in (b"", b"// #[must_use]\n            pub fn text<'a>\n"):
            candidate = dict(snapshots)
            candidate[path] = snapshots[path].replace(before, b"pub fn text<'a>") + fake
            with self.subTest(fake=fake), self.assertRaisesRegex(CHECKER.Refusal, "must-use"):
                CHECKER.validate_assembly(candidate)

    def test_reviewed_proof_import_identifier_digits_preserve_exact_binding(self):
        path = "crates/sail-api/src/proof_import_fixture.rs"
        original = (b"#[cfg(sail_verus)]\n"
            b"use vstd::arithmetic::power2::{pow2, lemma2_to64};\n"
            b"sail_spec! { proof fn ordinary2() {} }\n")
        stream = SOURCE.tokens(original.decode())
        start = next(i for i, token in enumerate(stream) if token.value == "use")
        end = next(i for i in range(start, len(stream)) if stream[i].value == ";")
        imports = [[token.value for token in stream[start:end + 1]]]
        digest = hashlib.sha256(CHECKER.json.dumps(imports, separators=(",", ":")).encode()).hexdigest()
        with mock.patch.dict(CHECKER.IMPORT_SHA256, {path: digest}):
            CHECKER.compiled_subset(path, original)
            for changed in (
                original.replace(b"power2", b"power3"),
                original.replace(b"vstd::", b"hidden::"),
                original.replace(b"cfg(sail_verus)", b"cfg(not(sail_verus))"),
                original + b"#[cfg(sail_verus)] fn unchecked2() -> bool { true }",
            ):
                with self.subTest(source=changed), self.assertRaises((CHECKER.Refusal, SOURCE.SourceRefusal)):
                    CHECKER.compiled_subset(path, changed)

    def test_actual_report_mode_body_and_native_delegate_remain_distinct(self):
        core = (ROOT / CHECKER.MODE_CORE).read_bytes()
        native = (ROOT / CHECKER.MODE_NATIVE).read_bytes()
        CHECKER.compiled_subset(CHECKER.MODE_CORE, core)
        CHECKER.compiled_subset(CHECKER.MODE_NATIVE, native)
        changed = native.replace(
            b"construct_report_verification_arguments(report_args, effective)",
            b"construct_report_verification_arguments(&[], effective)", 1)
        self.assertNotEqual(changed, native)
        with self.assertRaises(CHECKER.Refusal):
            CHECKER.compiled_subset(CHECKER.MODE_NATIVE, changed)
        changed = core.replace(b"use crate::acceptance::", b"use hidden::acceptance::", 1)
        with self.assertRaises((CHECKER.Refusal, SOURCE.SourceRefusal)):
            CHECKER.compiled_subset(CHECKER.MODE_CORE, changed)
        roles = CHECKER.source_roles({"dependencies": [CHECKER.MODE_CORE, CHECKER.MODE_NATIVE]})
        self.assertIn(CHECKER.MODE_CORE, roles["checked_source"])
        self.assertNotIn(CHECKER.MODE_NATIVE, roles["checked_source"])
        self.assertEqual(roles["bound_native_callers"][CHECKER.MODE_NATIVE],
            ["report_verification_arguments", "cargo_driver_options_with", "effective_verus_arguments"])

    def test_filename_body_and_native_admission_remain_distinct(self):
        core_path = "crates/sail-acceptance/src/inputs.rs"
        core = (ROOT / core_path).read_bytes()
        native = (ROOT / CHECKER.FILENAME_NATIVE).read_bytes()
        CHECKER.compiled_subset(core_path, core)
        CHECKER.compiled_subset(CHECKER.FILENAME_NATIVE, native)
        for before, after in (
            (b"encoded.as_bytes(),", b"decoded.as_bytes(),"),
            (b".then_some(decoded)", b".then_some(String::new())"),
            (b"let mut covered = journal.is_some();", b"let mut covered = true;"),
            (b"covered = false;", b"covered = true;"),
        ):
            changed = native.replace(before, after)
            self.assertNotEqual(changed, native)
            with self.subTest(before=before), self.assertRaises(CHECKER.Refusal):
                CHECKER.compiled_subset(CHECKER.FILENAME_NATIVE, changed)
        roles = CHECKER.source_roles({"dependencies": [core_path, CHECKER.FILENAME_NATIVE]})
        self.assertIn(core_path, roles["checked_source"])
        self.assertNotIn(CHECKER.FILENAME_NATIVE, roles["checked_source"])
        self.assertEqual(roles["bound_native_callers"][CHECKER.FILENAME_NATIVE],
            ["dependencies", "update"])

    def test_held_response_body_and_native_delegate_remain_distinct(self):
        core = (ROOT / CHECKER.HOLDING_CORE).read_bytes()
        native = (ROOT / CHECKER.HOLDING_NATIVE).read_bytes()
        CHECKER.compiled_subset(CHECKER.HOLDING_CORE, core)
        CHECKER.compiled_subset(CHECKER.HOLDING_NATIVE, native)
        for before, after in (
            (b"out.push(held_entry(previous, metadata));", b"out.push(held_entry(previous, None));"),
            (b"type HeldPayload = BoundPair<Expect, Vec<u8>>;", b"type HeldPayload = Vec<u8>;"),
            (b"if !self.held.put_metadata(metadata)", b"if self.held.put_metadata(metadata)"),
        ):
            changed = native.replace(before, after)
            self.assertNotEqual(changed, native)
            with self.subTest(before=before), self.assertRaises(CHECKER.Refusal):
                CHECKER.compiled_subset(CHECKER.HOLDING_NATIVE, changed)
        roles = CHECKER.source_roles({"dependencies": [CHECKER.HOLDING_CORE, CHECKER.HOLDING_NATIVE]})
        self.assertIn(CHECKER.HOLDING_CORE, roles["checked_source"])
        self.assertNotIn(CHECKER.HOLDING_NATIVE, roles["checked_source"])
        self.assertEqual(roles["bound_native_callers"][CHECKER.HOLDING_NATIVE],
            ["held_entry", "Pairer::drain", "Pairer::release", "Pairer::finish"])

    def test_complete_held_response_controls_preserve_runtime_mutation_scope(self):
        manifest = json.loads((ROOT / CHECKER.MANIFEST).read_text())
        entry = next(item for item in manifest["components"] if item["id"] == "query")
        source = (ROOT / CHECKER.HOLDING_CORE).read_text()
        controls = [control for control in entry["negative_controls"] if control["source"] == CHECKER.HOLDING_CORE]
        self.assertEqual(len(controls), 6)
        for control in controls:
            with self.subTest(control=control["name"]):
                SOURCE.runtime_mutation(source, control["before"], control["after"])
                CHECKER.compiled_subset(CHECKER.HOLDING_CORE,
                    source.replace(control["before"], control["after"]).encode())

    def test_executable_cfg_loading_and_unchecked_spec_refuse(self):
        for source in (b"#[cfg(sail_verus)] fn valid() -> bool { true }",
                b'include!("hidden.rs");', b"assume(false);", b"assume_specification[foo]() ensures false;", b"#[verifier::external_body] fn f() {}"):
            with self.subTest(source=source), self.assertRaises(CHECKER.Refusal):
                CHECKER.compiled_subset("crates/sail-acceptance/src/query.rs", source)

    def test_unchecked_private_token_constructor_refuses_even_when_stock_ignores_it(self):
        for source in (
            "pub fn unchecked_constructor() -> bool { true }",
            "sail_code! { pub fn unchecked_constructor() -> bool { true } }",
            "sail_code! { impl Token { pub fn unchecked_constructor() -> bool { true } } }",
        ):
            with self.subTest(source=source), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.checked_item_envelopes(source)
        SOURCE.checked_item_envelopes("sail_verified! { pub fn checked() -> (r:bool) requires(true) ensures(r) { true } }")

    def test_untrusted_ordering_cannot_substitute_the_report_being_authorized(self):
        source = (ROOT / "crates/sail-api/src/acceptance_sort.rs").read_text()
        SOURCE.candidate_forwarders(source)
        for before, after in (
            ("complete_report_ordered(report, policy,", "complete_report_ordered(other_report(), policy,"),
            ("report: &Report, policy:", "report: &OtherReport, policy:"),
            ("use crate::output::Report;", "use hidden::Report;"),
        ):
            changed = source.replace(before, after, 1)
            self.assertNotEqual(changed, source)
            with self.subTest(after=after), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.candidate_forwarders(changed)

    def test_ghost_set_union_member_call_is_not_an_erased_declaration(self):
        SOURCE.checked_item_envelopes("sail_spec! { pub open spec fn combine(a: Set<int>, b: Set<int>) -> Set<int> { a.union(b) } }")
        for declaration in ("pub union Hidden { value: u64 }", "pub type Hidden = u64;",
                "pub struct Hidden { value: u64 }", "pub enum Hidden { Value }",
                "pub trait Hidden {}", "impl Hidden {}", "pub const Hidden: u64 = 0;",
                "pub static Hidden: u64 = 0;", "x.union! { pub struct Hidden; }",
                "x.union { value: 0 }"):
            with self.subTest(declaration=declaration), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.checked_item_envelopes("sail_spec! { " + declaration + " }")

    def test_erased_import_or_function_cannot_change_executable_name_resolution(self):
        path = "crates/sail-acceptance/src/authority.rs"
        original = (ROOT / path).read_bytes()
        CHECKER.compiled_subset(path, original)
        for addition in (b"\nuse hidden::*;", b"\n#[cfg(sail_verus)] use super::inputs::byte_lt as exact_bytes;"):
            with self.subTest(addition=addition), self.assertRaises(CHECKER.Refusal):
                CHECKER.compiled_subset(path, original + addition)
        for erased in ("pub fn exact_bytes() -> bool { true }", "type Byte = bool;", "use hidden::*;"):
            with self.subTest(erased=erased), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.checked_item_envelopes("sail_spec! { " + erased + " }")

    def test_reviewed_pointer_equality_shadow_mutant_refuses(self):
        path = "crates/sail-acceptance/src/inputs.rs"
        original = (ROOT / path).read_bytes()
        mutation = original.replace(b"byte_lt(a.name, b.name)", b"eq(a.name, b.name)")
        self.assertNotEqual(mutation, original)
        mutation += b"\nuse std::ptr::*;\n#[cfg(sail_verus)] use super::inputs::byte_lt as eq;\n"
        with self.assertRaisesRegex(CHECKER.Refusal, "import bindings changed"):
            CHECKER.compiled_subset(path, mutation)

    def test_reviewed_api_assembly_is_accepted_and_any_other_module_refused(self):
        library = "crates/sail-acceptance/src/lib.rs"
        api = "crates/sail-api/src/lib.rs"
        reviewed = (CHECKER.ROOT / api).read_bytes()
        self.assertIn(b"pub mod stamp;", reviewed)
        self.assertEqual(hashlib.sha256(reviewed).hexdigest(), CHECKER.API_LIB_SHA256)
        snapshots = {library: (CHECKER.ROOT / library).read_bytes(),
            api: reviewed.replace(b"pub mod stamp;", b"pub mod stamp;\npub mod unreviewed;")}
        with self.assertRaisesRegex(CHECKER.Refusal, "API factory module assembly changed"):
            CHECKER.validate_assembly(snapshots)

    def test_working_assembly_detects_new_build_source_and_symlink_paths(self):
        with tempfile.TemporaryDirectory(prefix="sail-source-layout-") as temporary:
            root = Path(temporary)
            path = "crates/sail-api/src/lib.rs"
            source = root / path
            source.parent.mkdir(parents=True)
            source.write_bytes(b"original")
            snapshots = {path: b"original"}
            CHECKER.working_source_matches(root, snapshots)
            for crate in ("sail-api", "sail-cache"):
                build = root / "crates" / crate / "build.rs"
                build.parent.mkdir(parents=True, exist_ok=True)
                build.write_text("fn main() {}")
                with self.subTest(crate=crate), self.assertRaisesRegex(CHECKER.Refusal, "build script"):
                    CHECKER.working_source_matches(root, snapshots)
                build.unlink()
            extra = source.parent / "extra.rs"
            extra.write_bytes(b"extra")
            with self.assertRaisesRegex(CHECKER.Refusal, "discovery changed"):
                CHECKER.working_source_matches(root, snapshots)
            extra.unlink()
            outside = root / "outside"
            outside.write_bytes(b"original")
            source.unlink()
            source.symlink_to(outside)
            with self.assertRaisesRegex(CHECKER.Refusal, "symlink"):
                CHECKER.working_source_matches(root, snapshots)

    def test_complete_runner_rejects_build_script_created_during_stock_calls(self):
        # This is an orchestration failure control, not simulated proof evidence.
        # Keep real capture/layout/driver/result validation; replace only Git and
        # external runtime I/O, then add a Cargo auto-discovered file mid-run.
        import json
        import tomllib
        all_paths = CHECKER.COMMON.git(ROOT, "ls-tree", "-r", "--name-only", "HEAD").splitlines()
        fixed = {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml", "corpus/toolchain.toml",
            "xtask/src/layering.rs", "scripts/check-acceptance-proofs.py",
            "scripts/check-acceptance-refinements.py", "scripts/acceptance-source.py"}
        paths = [path for path in all_paths if path in fixed
            or path.startswith("crates/") and ("/src/" in path and path.endswith(".rs") or path.endswith("/Cargo.toml"))
            or path.startswith("proofs/") and path.endswith((".rs", ".json"))]
        snapshots = {path: (ROOT / path).read_bytes() for path in paths}
        manifest = json.loads(snapshots[CHECKER.MANIFEST])
        # This fixture simulates verifier I/O only to attack source recapture.
        # Give pending roots explicit synthetic inventories in this private
        # source-recapture attack fixture only. No verifier is executed and no
        # synthetic result supplies proof or qualification evidence.
        for entry in manifest["components"]:
            if entry.get("discovery_pending"):
                entry.pop("discovery_pending")
                entry["verified"] = 1
                entry["functions"] = ["check_" + entry["id"] + "::synthetic_capture_attack"]
        snapshots[CHECKER.MANIFEST] = json.dumps(manifest).encode()
        entries = {entry["id"]: entry for entry in manifest["components"]}
        pins = tomllib.loads(snapshots["corpus/toolchain.toml"].decode())
        with tempfile.TemporaryDirectory(prefix="sail-final-assembly-") as temporary:
            base = Path(temporary)
            root = base / "checkout"
            for path, content in snapshots.items():
                target = root / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(content)
            calls = {component: 0 for component in entries}
            def git(_root, *arguments):
                if arguments[0] == "rev-parse": return "f" * 40
                if arguments[0] == "ls-tree": return "\n".join(paths)
                if arguments[0] == "status": return ""
                self.fail("unexpected Git boundary")
            def stock(command, **_kwargs):
                component = Path(command[1]).stem.removeprefix("check_")
                entry = entries[component]
                broken = calls[component] > 0
                calls[component] += 1
                (root / "crates/sail-acceptance/build.rs").write_text("fn main() {}")
                document = {"verus": {"commit": pins["verus"]["commit"], "version": pins["verus"]["release"]},
                    "func-details": {name: {} for name in entry["functions"]},
                    "verification-results": {"is-verifying-entire-crate": True,
                        "encountered-vir-error": False, "success": not broken,
                        "encountered-error": broken, "errors": int(broken),
                        "verified": entry["verified"] - int(broken)}}
                return subprocess.CompletedProcess(command, int(broken), json.dumps(document), "")
            with mock.patch.object(CHECKER.COMMON, "git", side_effect=git), \
                    mock.patch.object(CHECKER, "captured_tree", return_value=snapshots), \
                    mock.patch.object(CHECKER.COMMON, "validated_runtime", return_value={}), \
                    mock.patch.object(CHECKER.COMMON, "proof_environment", return_value={}), \
                    mock.patch.object(CHECKER.subprocess, "check_output", return_value="commit-hash: " + pins["verus"]["rust_commit"]), \
                    mock.patch.object(CHECKER.subprocess, "run", side_effect=stock), \
                    mock.patch("builtins.print"):
                with self.assertRaisesRegex(CHECKER.Refusal, "build script"):
                    CHECKER.check(root, base / "archive", base / "runtime", base / "evidence", 120)
            self.assertEqual(sum(calls.values()), sum(1 + len(e["negative_controls"]) for e in entries.values()))
            self.assertFalse((base / "evidence/report.json").exists())

    def test_indexed_owner_constructor_and_private_state_are_closed(self):
        source = (ROOT / "crates/sail-acceptance/src/cache_indexed.rs").read_text()
        SOURCE.candidate_indexed_policy(source)
        for before, after in (
            ("        slots: CountedSlots<Value, Stamp>,", "        pub slots: CountedSlots<Value, Stamp>,"),
            ("pub struct IndexedSlots<Value, Stamp>", "#[derive(Default)]\npub struct IndexedSlots<Value, Stamp>"),
            ("        order: BTreeMap<u64, [u8; 32]>,", "        order: BTreeMap<u64, [u8; 32]>, shadow: bool,"),
        ):
            self.assertEqual(source.count(before), 1)
            with self.subTest(after=after), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.candidate_indexed_policy(source.replace(before, after))
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.candidate_indexed_policy(source + "\npub fn unreviewed_factory() {}\n")

    def test_indexed_owner_admission_contract_and_readonly_api_are_closed(self):
        source = (ROOT / "crates/sail-acceptance/src/cache_indexed.rs").read_text()
        for before, after in (
            ("pub fn empty() -> (out: Self)\n                requires (true)",
                "pub fn empty() -> (out: Self)\n                requires (false)"),
            ("pub fn order(&self) -> (out: &BTreeMap<u64, [u8; 32]>)",
                "pub fn order(&mut self) -> (out: &mut BTreeMap<u64, [u8; 32]>)"),
            ("use crate::inputs::byte_eq;", "use unreviewed::byte_eq;"),
        ):
            self.assertEqual(source.count(before), 1)
            with self.subTest(after=after), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.candidate_indexed_policy(source.replace(before, after))

    def test_indexed_owner_views_and_bijection_cannot_be_detached(self):
        source = (ROOT / "crates/sail-acceptance/src/cache_indexed.rs").read_text()
        for before, after in (
            ("-> CountedSlots<Value, Stamp> { self.slots }", "-> CountedSlots<Value, Stamp> { choose|s| true }"),
            ("-> Map<u64, [u8; 32]> { self.order@ }", "-> Map<u64, [u8; 32]> { Map::empty() }"),
            ("slots.valid()\n            && order.len()", "true\n            && order.len()"),
        ):
            self.assertEqual(source.count(before), 1)
            with self.subTest(after=after), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.candidate_indexed_policy(source.replace(before, after))

    def test_indexed_owner_runtime_fault_still_reaches_the_verifier(self):
        source = (ROOT / "crates/sail-acceptance/src/cache_indexed.rs").read_text()
        before, after = "{ self.slots.get(key) }", "{ None }"
        self.assertEqual(source.count(before), 1)
        SOURCE.runtime_mutation(source, before, after)
        SOURCE.candidate_indexed_policy(source.replace(before, after))

    def test_no_unwind_method_keeps_complete_contract_and_loop_guards(self):
        source = """sail_no_unwind_method! {
            fn drain(&mut self) -> (out: ())
            requires ({ let ok = true; ok }) ensures (if true {true} else {false})
            { sail_while! { (self.pending) invariant(true) decreases(self.count)
                { self.pending = false; } } }
        }"""
        SOURCE.runtime_mutation(source, "self.pending = false;", "self.pending = true;")
        for before, after in (("let ok = true", "let ok = false"),
                ("invariant(true)", "invariant(false)"),
                ("sail_no_unwind_method", "sail_method")):
            with self.subTest(before=before), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.runtime_mutation(source, before, after)

    def test_drop_accepts_only_exact_trait_signature_and_real_body(self):
        source = "sail_drop! { fn drop(&mut self) { self.drain(); sail_proof! { assert(self.empty_view()); } } }"
        SOURCE.runtime_mutation(source, "self.drain();", "{}")
        for before, after in (("fn drop", "fn other"), ("&mut self", "&self"),
                ("&mut self", "&mut other"),
                ("{ self.drain();", "ensures (true) { self.drain();")):
            with self.subTest(before=before), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.runtime_mutation(source, before, after)

    def test_snapshot_is_erased_and_cannot_hide_a_checked_body(self):
        source = """sail_no_unwind_method! { fn drain(&mut self) -> (out: ())
            requires (true) ensures (true)
            { sail_snapshot!(saved = self.length_view()); self.pending = false; }
        }"""
        SOURCE.runtime_mutation(source, "self.pending = false;", "self.pending = true;")
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.runtime_mutation(source, "self.length_view()", "self.other_view()")
        hidden = "sail_snapshot!(saved = { sail_drop! { fn drop(&mut self) { self.drain(); } } 0 });"
        self.assertEqual(SOURCE.executable_envelopes(hidden), [])
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.runtime_mutation(hidden, "self.drain();", "{}")

    def test_erased_semicolon_cannot_masquerade_as_a_runtime_fault(self):
        for wrapper in ("sail_proof!", "proof"):
            for count in range(4):
                before = "{ " + wrapper + " { assert(true); }" + ";" * count + " true }"
                source = "sail_no_unwind_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
                for remaining in range(4):
                    after = "{ " + wrapper + " { assert(false); }" + ";" * remaining + " true }"
                    with self.subTest(wrapper=wrapper, count=count, remaining=remaining), self.assertRaises(SOURCE.SourceRefusal):
                        SOURCE.runtime_mutation(source, before, after)
                with self.subTest(wrapper=wrapper, count=count), self.assertRaises(SOURCE.SourceRefusal):
                    SOURCE.runtime_mutation(source, before, "{ true }")
                SOURCE.runtime_mutation(source, before, before[:-6] + "false }")
        for binding in ("saved", "mut saved"):
            for count in range(4):
                before = "{ sail_snapshot!(" + binding + " = 1)" + ";" * count + " true }"
                source = "sail_no_unwind_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
                with self.subTest(binding=binding, count=count), self.assertRaises(SOURCE.SourceRefusal):
                    SOURCE.runtime_mutation(source, before, "{ true }")
                SOURCE.runtime_mutation(source, before, before[:-6] + "false }")

    def test_selected_guard_control_cannot_be_omitted(self):
        import json
        manifest = json.loads((ROOT / CHECKER.MANIFEST).read_text())
        snapshots = {path: (ROOT / path).read_bytes() for component in CHECKER.COMPONENTS
            for path in CHECKER.dependency_paths(component)}
        CHECKER.inventory(ROOT, manifest, snapshots)
        manifest["components"][0]["negative_controls"].pop()
        with self.assertRaisesRegex(CHECKER.Refusal, "selected mutation inventory"):
            CHECKER.inventory(ROOT, manifest, snapshots)

    def test_captured_driver_uses_snapshots_not_current_paths(self):
        component = "inputs"
        entry = {"id": component, "source": "proofs/refinement/inputs.rs",
            "dependencies": CHECKER.dependency_paths(component)}
        snapshots = {path: (ROOT / path).read_bytes() for path in entry["dependencies"]}
        _, _, files = CHECKER.captured_driver(entry, snapshots)
        self.assertEqual(files["core_inputs.rs"], snapshots["crates/sail-acceptance/src/inputs.rs"])
        entry["dependencies"] = entry["dependencies"][:-1]
        with self.assertRaises(CHECKER.Refusal):
            CHECKER.captured_driver(entry, snapshots)

    def test_git_batch_ignores_replace_refs_export_attributes_and_inherited_redirection(self):
        with tempfile.TemporaryDirectory(prefix="sail-refinement-git-") as temporary:
            root = Path(temporary)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            commits = []
            for content in ("original $Format:%H$", "replacement"):
                (root / "proof.rs").write_text(content)
                (root / ".gitattributes").write_text("proof.rs export-subst\n")
                subprocess.run(["git", "-C", str(root), "add", "."], check=True)
                subprocess.run(["git", "-C", str(root), "-c", "user.name=Proof Fixture",
                    "-c", "user.email=fixture@example.invalid", "-c", "commit.gpgsign=false",
                    "commit", "-qm", "test: capture fixture"], check=True)
                commits.append(CHECKER.COMMON.git(root, "rev-parse", "HEAD"))
            subprocess.run(["git", "-C", str(root), "replace", commits[0], commits[1]], check=True)
            with mock.patch.dict(os.environ, {
                "GIT_DIR": str(root / "missing-git"), "GIT_WORK_TREE": str(root / "wrong-tree"),
                "GIT_OBJECT_DIRECTORY": str(root / "wrong-objects"), "GIT_CONFIG_COUNT": "1",
                "GIT_CONFIG_KEY_0": "core.fsmonitor", "GIT_CONFIG_VALUE_0": "malformed-helper",
            }):
                captured = CHECKER.captured_tree(root, commits[0], ["proof.rs"])
            self.assertEqual(captured["proof.rs"], b"original $Format:%H$")


class RuntimeControlTests(unittest.TestCase):
    """Negative credit requires an executable fault with intact obligations."""

    def test_runtime_control_skips_nested_contract_braces(self):
        source = """sail_method! {
            fn compare(x: bool) -> (accepted: bool)
                requires ({ let nested = true; nested })
                ensures (accepted == x, if accepted {1nat} else {0nat} == 0nat)
            { if !x { return false; } true }
        }"""
        SOURCE.runtime_mutation(source, "{ if !x { return false; } true }",
            "{ if !x { return false; } false }")
        # The historical #468 selector must refuse before invoking Stock.
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "contract or non-runtime"):
            SOURCE.runtime_mutation(source, "1nat", "false")
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "contract or non-runtime"):
            SOURCE.runtime_mutation(source, "let nested = true", "let nested = false")

    def test_reused_projection_does_not_reuse_another_sources_runtime_location(self):
        warm = "sail_method! { fn f() -> (ok: bool) requires (false) ensures (ok) { true } }"
        SOURCE.runtime_mutation(warm, "true", "false")
        # Same method and selector, but the only selected token is now a contract.
        different = "sail_method! { fn f() -> (ok: bool) requires (true) ensures (ok) { false } }"
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "contract or non-runtime"):
            SOURCE.runtime_mutation(different, "true", "false")
        SOURCE.runtime_mutation(warm, "true", "false")

    def test_runtime_control_preserves_loop_contracts_and_selects_actual_loop_code(self):
        source = """sail_method! {
            fn checked() -> (ok: bool) requires (true) ensures (ok)
            { let mut n = 0; sail_while! { (n < 1)
                invariant(n <= 1, if n == 0 {true} else {n == 1})
                decreases(1 - n) { n += 1; } } n == 1 }
        }"""
        for before, after in (
            ("n <= 1", "n < 1"),
            ("1 - n", "2 - n"),
            ("{true} else", "{false} else"),
            ("invariant(n <= 1", "invariant(n <= 2"),
        ):
            with self.subTest(before=before), self.assertRaisesRegex(
                    SOURCE.SourceRefusal, "loop contract"):
                SOURCE.runtime_mutation(source, before, after)
        SOURCE.runtime_mutation(source, "(n < 1)", "(n < 0)")
        SOURCE.runtime_mutation(source, "n += 1;", "n += 2;")
        SOURCE.runtime_mutation(source, "} n == 1 }", "} n == 0 }")

    def test_runtime_control_refuses_loop_contract_changes_inside_whole_method(self):
        method = "fn f() -> (ok: bool) requires (true) ensures (ok) { sail_while! { (false) invariant(true) decreases(0) { } } true }"
        source = "sail_method! { " + method + " }"
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "loop contract"):
            SOURCE.runtime_mutation(source, method, method.replace("invariant(true)", "invariant(false)").replace("} true }", "} false }"))
        SOURCE.runtime_mutation(source, method, method.replace("} true }", "} false }"))

    def test_runtime_control_refuses_erased_and_proof_only_selectors(self):
        source = """sail_spec! { spec fn ghost() -> bool { true } }
        sail_method! {
            fn checked() -> (answer: bool) requires (true) ensures (answer)
            { sail_proof! { assert(true); } true }
        }"""
        for before, after in (
            ("spec fn ghost() -> bool { true }", "spec fn ghost() -> bool { false }"),
            ("assert(true)", "assert(false)"),
            ("sail_proof! { assert(true); }", "sail_proof! { assert(false); }"),
        ):
            with self.subTest(before=before), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.runtime_mutation(source, before, after)
        SOURCE.runtime_mutation(source,
            "{ sail_proof! { assert(true); } true }",
            "{ sail_proof! { assert(true); } false }")

    def test_erased_proof_semicolon_cannot_masquerade_as_a_runtime_fault(self):
        for wrapper in ("sail_proof!", "proof"):
            for count in range(4):
                before = "{ " + wrapper + " { assert(true); }" + ";" * count + " true }"
                source = "sail_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
                for remaining in range(4):
                    after = "{ " + wrapper + " { assert(false); }" + ";" * remaining + " true }"
                    with self.subTest(wrapper=wrapper, count=count, remaining=remaining), self.assertRaises(SOURCE.SourceRefusal):
                        SOURCE.runtime_mutation(source, before, after)
                with self.subTest(wrapper=wrapper, count=count), self.assertRaises(SOURCE.SourceRefusal):
                    SOURCE.runtime_mutation(source, before, "{ true }")
                # Real runtime mutations stay accepted with every empty tail.
                SOURCE.runtime_mutation(source, before, before[:-6] + "false }")

    def test_runtime_control_cannot_hide_an_envelope_in_ghost_code(self):
        method = "sail_method! { fn hidden() -> (x: bool) requires (true) ensures (x) { true } }"
        for wrapper in ("sail_spec! { %s }", "sail_proof! { %s }", "proof { %s }"):
            source = wrapper % method
            self.assertEqual(SOURCE.executable_envelopes(source), [])
            with self.subTest(wrapper=wrapper), self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.runtime_mutation(source, "{ true }", "{ false }")

    def test_runtime_control_refuses_nested_runtime_declarations(self):
        for nested in (
            "sail_method! { fn hidden() -> (x: bool) requires (true) ensures (if x {1nat} else {0nat} == 0nat) { true } }",
            "fn hidden() -> bool requires true ensures if result {1nat} else {0nat} == 0nat { true }",
        ):
            source = "sail_method! { fn outer() -> (ok: bool) requires (true) ensures (ok) { " + nested + " true } }"
            with self.subTest(nested=nested), self.assertRaisesRegex(
                    SOURCE.SourceRefusal, "nested runtime function"):
                SOURCE.runtime_mutation(source, "1nat", "false")

    def test_runtime_control_keeps_contracts_even_with_whole_method_selector(self):
        source = "sail_verified! { fn f() -> (ok: bool) requires (true) ensures (ok) { true } }"
        method = "fn f() -> (ok: bool) requires (true) ensures (ok) { true }"
        SOURCE.runtime_mutation(source, method, method[:-6] + "false }")
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "contract or non-runtime"):
            SOURCE.runtime_mutation(source, method, method.replace("ensures (ok)", "ensures (true)"))

    def test_runtime_control_preserves_erased_proofs_with_executable_edits(self):
        before = "{ sail_proof! { assert(true); } true }"
        source = "sail_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
        for after in (
            "{ sail_proof! { assert(false); } true && true }",
            "{ true && true }",
            "{ sail_proof! { assert(true); assert(false); } true && true }",
        ):
            with self.subTest(after=after), self.assertRaisesRegex(SOURCE.SourceRefusal, "erased proof"):
                SOURCE.runtime_mutation(source, before, after)
        SOURCE.runtime_mutation(source, before, "{ sail_proof! { assert(true); } false }")

    def test_runtime_control_cannot_move_proof_guidance_between_bodies(self):
        first = "sail_method! { fn f() -> (out: bool) requires (true) ensures (out) { sail_proof! { assert(true); } true } }"
        second = "sail_method! { fn g() -> (out: bool) requires (true) ensures (out) { true } }"
        source = first + second
        changed = first.replace("{ sail_proof! { assert(true); } true }", "{ true && true }")
        changed += second.replace("{ true }", "{ sail_proof! { assert(true); } true }")
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "erased proof"):
            SOURCE.runtime_mutation(source, source, changed)

    def test_runtime_control_cannot_move_proof_across_runtime_assignment(self):
        for proof in ("sail_proof! { assert(x); }", "proof { assert(x); }"):
            before = "{ let mut x = true; " + proof + " x = false; true }"
            source = "sail_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
            after = "{ let mut x = true; x = false; " + proof + " true && true }"
            with self.subTest(proof=proof), self.assertRaisesRegex(
                    SOURCE.SourceRefusal, "both sides of erased proof"):
                SOURCE.runtime_mutation(source, before, after)
            # Moving in the other direction also changes proof context.
            with self.subTest(reverse=proof), self.assertRaisesRegex(
                    SOURCE.SourceRefusal, "both sides of erased proof"):
                SOURCE.runtime_mutation(source.replace(before, after), after, before)

    def test_runtime_control_refuses_ambiguous_edits_on_both_sides_of_proof(self):
        before = "{ let x = true; sail_proof! { assert(x); } if x { true } else { false } }"
        source = "sail_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
        after = "{ let x = false; sail_proof! { assert(x); } if !x { false } else { true } }"
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "both sides of erased proof"):
            SOURCE.runtime_mutation(source, before, after)
        SOURCE.runtime_mutation(source, before, before.replace("let x = true;", "let x = false;"))
        SOURCE.runtime_mutation(source, before, before.replace("if x", "if !x"))

    def test_runtime_control_refuses_relocation_with_changed_repeated_expressions(self):
        before = "{ let mut x = true == true; sail_proof! { assert(x); } x = false; true }"
        source = "sail_method! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
        after = "{ let mut x = true; x = false == true; sail_proof! { assert(x); } true && true }"
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "both sides of erased proof"):
            SOURCE.runtime_mutation(source, before, after)

    def test_runtime_control_refuses_bare_verification_syntax(self):
        before = "{ true }"
        source = "sail_verified! { fn f() -> (out: bool) requires (true) ensures (out) " + before + " }"
        for statement in ("assert(false);", "assert forall |x: int| x == 0 by {};",
                "hide(f);", "reveal(f);", "reveal_with_fuel(f, 0);", "assume(false);"):
            with self.subTest(statement=statement), self.assertRaisesRegex(
                    SOURCE.SourceRefusal, "verification-only syntax"):
                SOURCE.runtime_mutation(source, before, "{ " + statement + " true }")
        SOURCE.runtime_mutation(source, before, "{ false }")

    def test_inventory_and_capture_refuse_contract_only_control(self):
        import copy
        import json
        manifest = copy.deepcopy(json.loads((ROOT / CHECKER.MANIFEST).read_text()))
        entry = manifest["components"][0]
        control = entry["negative_controls"][0]
        control["before"] = "ensures (result.contents() == Seq::<T>::empty())"
        control["after"] = "ensures (true)"
        snapshots = {path: (ROOT / path).read_bytes() for component in CHECKER.COMPONENTS
            for path in CHECKER.dependency_paths(component)}
        self.assertEqual(snapshots[control["source"]].decode().count(control["before"]), 1)
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "contract or non-runtime"):
            CHECKER.inventory(ROOT, manifest, snapshots)
        with self.assertRaisesRegex(SOURCE.SourceRefusal, "contract or non-runtime"):
            CHECKER.captured_driver(entry, snapshots, control)


class SourceEnvelopeCacheTests(unittest.TestCase):
    """Only the same immutable source and proof mode share successful checks."""

    def setUp(self):
        SOURCE._cached_item_envelopes.cache_clear()
        self.addCleanup(SOURCE._cached_item_envelopes.cache_clear)

    def test_exact_source_cache_preserves_changed_source_and_proof_refusals(self):
        good = "sail_verified! { fn checked() -> (out:bool) requires(true) ensures(out) { true } }"
        SOURCE.checked_item_envelopes(good)
        SOURCE.checked_item_envelopes(good)
        self.assertEqual(SOURCE._cached_item_envelopes.cache_info().hits, 1)
        bad = good + "\npub fn unchecked() -> bool { true }"
        for _ in range(2):
            with self.assertRaises(SOURCE.SourceRefusal):
                SOURCE.checked_item_envelopes(bad)
        self.assertEqual(SOURCE._cached_item_envelopes.cache_info().currsize, 1)
        proof = "verus! { fn proof_only() -> bool { true } }"
        SOURCE.checked_item_envelopes(proof, proof=True)
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.checked_item_envelopes(proof, proof=False)

    def test_source_subclass_cannot_spoof_a_cached_source(self):
        good = "sail_verified! { fn checked() -> (out:bool) requires(true) ensures(out) { true } }"
        bad = good + "\nfn unchecked() -> bool { true }"

        class SpoofSource(str):
            def __hash__(self):
                return hash(good)

            def __eq__(self, other):
                return True

        SOURCE.checked_item_envelopes(good)
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.checked_item_envelopes(SpoofSource(bad))

    def test_unusual_proof_truth_preserves_uncached_behavior(self):
        class ChangingProof:
            def __init__(self):
                self.enabled = True

            def __bool__(self):
                value = self.enabled
                self.enabled = not value
                return value

        proof = "verus! { fn proof_only() -> bool { true } }"
        mode = ChangingProof()
        SOURCE.checked_item_envelopes(proof, proof=mode)
        with self.assertRaises(SOURCE.SourceRefusal):
            SOURCE.checked_item_envelopes(proof, proof=mode)
        self.assertEqual(SOURCE._cached_item_envelopes.cache_info().currsize, 0)


if __name__ == "__main__":
    unittest.main()
