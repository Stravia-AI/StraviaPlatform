"""Use one native CLI against a live, replaceable host catalog and a loopback model."""

import base64
import json
import socket

import pytest

from tests.common.helpers import create_scoped_project
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import Relay, piped
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import rejected, success
from tests.e2e.storage.test_cli_catalog import catalog_host
from tests.e2e.storage.test_cost_and_billing import admin, priced_route
from tests.e2e.storage.test_usage_statistics import usage_env  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def test_agent_shortcut_follows_project_access_and_wait(cli, usage_env, stravia_binary, tmp_path):
    env = usage_env
    _, route, key = priced_route(env, "cli-agent")
    project = key["project_id"]
    unbound = create_scoped_project(env["admin"], env["auth"], [])
    config = tmp_path / "home/.stravia-cli/config.toml"
    with catalog_host(env, stravia_binary, "--test-cli-accounting", route["id"]):
        authorize(cli, env, project)
        assert "agent accounting" in success(cli("commands", "--all"))["commands"]
        assert "accounting" in cli("agent", "--help").stdout
        names = [t["name"] for t in success(cli("tools", "list"))["tools"]]
        assert [name for name in names if name.startswith("agent_")] == ["agent_accounting"]
        shortcut = ("agent", "accounting")
        help_text = cli(*shortcut, "--help").stdout
        assert "prompt" in help_text and "--wait" in help_text
        assert "agent accounting" not in success(cli("commands", "--all", "--project", unbound))["commands"]
        rejected(cli(*shortcut, "--help", "--project", unbound), 4)
        rejected(cli(*shortcut, "not allowed", "--project", unbound), 4)
        for private in ("media_understanding", "audio_understanding"):
            rejected(cli("tools", "describe", "agent_" + private), 4)
            assert private.replace("_", "-") not in cli("agent", "--help").stdout
        for name in ("tasks", "StraviaRead"):
            config.write_text(f"[tools]\n{name} = false\n")
            assert "--wait" not in cli(*shortcut, "--help").stdout
            rejected(cli(*shortcut, "do not submit", "--wait"), 4)
        config.write_text("[tools]\nagent_accounting = false\n")
        assert "agent accounting" not in success(cli("commands", "--all"))["commands"]
        rejected(cli(*shortcut, "disabled"), 4)
        rejected(cli("tools", "call", "agent_accounting", "--args", '{"prompt":"disabled","artifacts":[]}'), 4)
        config.unlink()
        assert not env["attempts"]
        answer = success(cli(*shortcut, "first request", "--wait"))
        assert answer["name"] == "agent_accounting" and answer["structured_content"]["output"] == "ok"
        admin(env, "PATCH", f"projects/{project}", {"allow_all_models": False, "model_ids": []})
        assert "agent accounting" not in success(cli("commands", "--all"))["commands"]
        rejected(cli(*shortcut, "revoked"), 4)
        rejected(cli("tools", "call", "agent_accounting", "--args", '{"prompt":"revoked","artifacts":[]}'), 4)
        assert sum(env["attempts"].values()) == 1


def test_agent_files_and_turn_references_stay_in_their_project(cli, usage_env, stravia_binary, tmp_path):
    env = usage_env
    _, route, key = priced_route(env, "cli-research", input_modalities=("text", "file"))
    project = key["project_id"]
    other = create_scoped_project(env["admin"], env["auth"], [route["id"]])
    data = b"facts for the first turn"
    (tmp_path / "repo/notes.txt").write_bytes(data)
    with catalog_host(env, stravia_binary, "--test-cli-accounting", route["id"]):
        authorize(cli, env, project)
        info = success(cli("tools", "describe", "agent_accounting"))["tool"]
        assert {"prompt", "artifacts", "previous_path"} <= info["input_schema"]["properties"].keys()
        first = success(cli("agent", "accounting", "find the dates", "--file", "notes.txt"))
        turn = first["structured_content"]
        assert turn["output"] == "ok" and turn["path"].startswith("stravia://turns/")
        asset, = first["files"]
        assert asset["size"] == len(data)
        message, = env["attempts"]
        assert "find the dates" in message and base64.b64encode(data).decode() in message
        follow = ("agent", "accounting", "compare dates", "--previous-path", turn["path"])
        denied = cli(*follow, "--project", other)
        rejected(denied, 1)
        assert "reference_unavailable" in denied.stderr
        assert sum(env["attempts"].values()) == 1
        second = success(cli(*follow))["structured_content"]
        assert second["output"] == "ok" and second["path"] != turn["path"]
        assert any("compare dates" in message for message in env["attempts"])
        args = {"prompt": "compare dates", "previous_path": turn["path"], "artifacts": []}
        generic = success(cli("tools", "call", info["name"], "--args", json.dumps(args)))["structured_content"]
        assert generic["output"] == second["output"] and generic["completion"] == second["completion"]
        assert sum(env["attempts"].values()) == 3
        piped_result = success(piped(cli, "second document", "agent", "accounting", "new topic", "--file", "-"))
        assert piped_result["files"][0]["size"] == 15
        assert any(base64.b64encode(b"second document").decode() in message for message in env["attempts"])
        help_text = cli("agent", "accounting", "--help").stdout
        assert "--file" in help_text and "--previous-path" in help_text


def publish(catalog, *entries):
    pending = catalog.with_suffix(".tmp")
    pending.write_text(json.dumps(entries), encoding="utf-8")
    pending.replace(catalog)


def test_live_extension_changes_and_local_preferences(cli, usage_env, stravia_binary, tmp_path):
    env = usage_env
    catalog = env["data_dir"] / "extensions.json"
    publish(catalog)
    name = "extension.count"
    repo = tmp_path / "repo"
    child = repo / "child"
    child.mkdir()
    (child / "notes.txt").write_text("a file whose contents are not a tool argument")

    def visible(cwd=child):
        return name in {t["name"] for t in success(cli("tools", "list", cwd=cwd))["tools"]}

    def count(cwd=child, **arguments):
        return cli("tools", "call", name, "--args", json.dumps(arguments), cwd=cwd)

    with catalog_host(env, stravia_binary, "--test-cli-catalog", str(catalog)):
        authorize(cli, env)
        entry = {"name": name, "user_id": success(cli("status"))["user"]["id"], "project_id": "default", "parameter": "text"}
        assert not visible()
        publish(catalog, entry)
        assert visible() and name not in success(cli("commands", "--all"))["commands"]
        listed = {t["name"]: t for t in success(cli("tools", "list"))["tools"]}
        assert "StraviaRead" in listed and listed[name]["description"] is None
        assert success(cli("tools", "describe", name))["tool"] == listed[name]
        assert name in cli.terminal("tools", "list").splitlines()
        description = cli.terminal("tools", "describe", name)
        assert name in description.splitlines() and '"text"' in description and "Input:" in description
        assert success(count(text="中文abc"))["structured_content"] == {"characters": 5}
        publish(catalog, {**entry, "parameter": "sentence"})
        assert success(cli("tools", "describe", name))["tool"]["input_schema"]["required"] == ["sentence"]
        rejected(count(text="old"), 2)
        assert success(count(sentence="notes.txt"))["structured_content"] == {"characters": 9}

        disabled = '[tools]\n"extension.count" = false\n'
        (tmp_path / "home/.stravia-cli/config.toml").write_text(disabled)
        assert not visible()
        rejected(cli("tools", "describe", name), 4)
        rejected(count(sentence="disabled"), 4)
        config = tmp_path / "home/.stravia-cli/config.toml"
        config.write_text('[tools]\n"extension.count" = true\n')
        assert visible() and success(count(sentence="on"))["structured_content"] == {"characters": 2}
        config.write_text(disabled)
        assert not visible() and not visible(repo)
        rejected(count(sentence="nearest"), 4)
        rejected(count(cwd=repo, sentence="parent"), 4)
        config.write_text('[tools]\n"extension.count" = true\n')
        assert visible() and visible(repo)

        for change in ({"scope": "group/reports"}, {"user_id": "another-user"}, {"project_id": "another-project"}):
            publish(catalog, {**entry, **change})
            assert not visible()
            rejected(cli("tools", "describe", name), 4)
            rejected(count(text="no longer visible"), 4)
        publish(catalog, entry)
        assert visible()
        publish(catalog)
        assert not visible()
        rejected(count(text="removed"), 4)


def test_scope_selects_commands_and_same_named_tools_without_fallback(cli, usage_env, stravia_binary, tmp_path):
    env = usage_env
    catalog = env["data_dir"] / "extensions.json"
    publish(catalog)
    scope = ("--scope", "group/reports")
    name = "extension.count"
    with catalog_host(env, stravia_binary, "--test-cli-catalog", str(catalog)):
        authorize(cli, env)
        common = {"name": name, "user_id": success(cli("status"))["user"]["id"], "project_id": "default", "parameter": "text"}
        report = {**common, "scope": "group/reports", "parameter": "title"}
        publish(catalog, common, report)
        assert "read" in success(cli("commands", "--all"))["commands"]
        assert "read" not in success(cli("commands", "--all", *scope))["commands"]
        assert "--scope" in cli("tools", "list", "--help").stdout
        help_text = cli(*scope, "tools", "call", "--help").stdout
        assert "--args" in help_text and "--wait" not in help_text
        tool, = success(cli("tools", "list", "--scope=group/reports"))["tools"]
        assert tool == success(cli("tools", "describe", name, *scope))["tool"]
        assert tool["input_schema"]["required"] == ["title"]
        assert success(cli("tools", "describe", name))["tool"]["input_schema"]["required"] == ["text"]
        call = ("tools", "call", name, "--args")
        rejected(cli(*call, '{"text":"abc"}', *scope), 2)
        assert success(cli(*call, '{"title":"abc"}', *scope))["structured_content"] == {"characters": 3}
        publish(catalog, common, {**report, "parameter": "heading"})
        rejected(cli(*call, '{"title":"abc"}', *scope), 2)
        assert success(cli(*scope, *call, '{"heading":"test"}'))["structured_content"] == {"characters": 4}
        rejected(cli(*call, '{"heading":"test"}', *scope, "--wait"), 4)
        (tmp_path / "home/.stravia-cli/config.toml").write_text('[tools]\n"extension.count" = false\n')
        assert not success(cli("tools", "list", *scope))["tools"]
        rejected(cli(*call, '{"heading":"test"}', *scope), 4)
        (tmp_path / "home/.stravia-cli/config.toml").unlink()
        publish(catalog, common, {**report, "user_id": "another-user"})
        for command in (("commands",), ("tools", "list"), ("tools", "describe", name), (*call, '{"text":"abc"}')):
            rejected(cli(*command, *scope), 4)
        assert success(cli(*call, '{"text":"ok"}'))["structured_content"] == {"characters": 2}
        for command in (("system", "status"), ("project", "get"), ("status",), ("project", "list")):
            rejected(cli(*command, *scope), 2)
        for invalid in (("--scope=",), (*scope, *scope), ("--scope", "  "), ("--scope", "a\nb")):
            rejected(cli("tools", "list", *invalid), 2)


def test_extension_rechecks_the_live_contract_after_discovery(cli, usage_env, stravia_binary):
    env = usage_env
    catalog = env["data_dir"] / "extensions.json"
    publish(catalog)
    name = "extension.count"

    class ChangeAtSubmit(Relay):
        base = env["admin"]

        def do_POST(self):
            if self.path.endswith("/tools/" + name):
                publish(catalog, replacement)
            super().do_POST()

    with catalog_host(env, stravia_binary, "--test-cli-catalog", str(catalog)), loopback(ChangeAtSubmit) as instance:
        authorize(cli, env, instance=instance)
        entry = {"name": name, "user_id": success(cli("status"))["user"]["id"], "project_id": "default", "parameter": "text"}
        for change, code in (({"parameter": "new"}, 2), ({"user_id": "revoked"}, 4)):
            publish(catalog, entry)
            assert success(cli("tools", "describe", name))["tool"]["input_schema"]["required"] == ["text"]
            replacement = {**entry, **change}
            rejected(cli("tools", "call", name, "--args", '{"text":"stale"}'), code)


def test_extension_display_blocks_survive_handoff_wait_and_restart(cli, usage_env, stravia_binary):
    env = usage_env
    catalog = env["data_dir"] / "extensions.json"
    flags = ("--test-cli-catalog", str(catalog))
    publish(catalog)
    name = "extension.count"
    command = ("tools", "call", name, "--args", '{"text":"proof"}')
    with catalog_host(env, stravia_binary, *flags):
        authorize(cli, env)
        entry = {"name": name, "user_id": success(cli("status"))["user"]["id"],
                 "project_id": "default", "parameter": "text"}
        publish(catalog, entry)
        fast = success(cli(*command))
        assert fast["content"] == [{"type": "text", "text": "5 characters"}]
        assert fast["structured_content"] == {"characters": 5}
    with socket.create_server(("127.0.0.1", 0)) as barrier, catalog_host(
        env, stravia_binary, *flags, "--test-tool-wait-elapsed",
    ):
        barrier.settimeout(10)
        publish(catalog, {**entry, "barrier_port": barrier.getsockname()[1]})
        with cli.running(*command, "--wait") as process:
            with barrier.accept()[0] as connection:
                progress = process.stderr.readline()
                assert "stravia://tool-executions/" in progress
                connection.sendall(b"1")
            stdout, stderr = process.communicate(timeout=10)
            assert process.returncode == 0, stderr
        waited = json.loads(stdout)
        task = waited["structured_content"]["path"]
        assert task in progress and waited["content"] == fast["content"]
        assert waited["structured_content"] == {"status": "completed", "path": task, "result": fast["structured_content"]}
        queried = success(cli("tasks", task))
        assert queried["content"] == waited["content"] and queried["structured_content"] == waited["structured_content"]
    with catalog_host(env, stravia_binary, *flags):
        assert success(cli("tasks", task)) == queried
        publish(catalog)
        rejected(cli("tasks", task), 4)


def test_scoped_task_rechecks_its_original_scope_even_for_same_name(cli, usage_env, stravia_binary):
    env = usage_env
    catalog = env["data_dir"] / "extensions.json"
    publish(catalog)
    with socket.create_server(("127.0.0.1", 0)) as barrier, catalog_host(
        env, stravia_binary, "--test-cli-catalog", str(catalog), "--test-tool-wait-elapsed",
    ):
        barrier.settimeout(10)
        authorize(cli, env)
        entry = {"name": "extension.count", "user_id": success(cli("status"))["user"]["id"],
                 "project_id": "default", "parameter": "text"}
        publish(catalog, entry, {**entry, "scope": "group/reports", "barrier_port": barrier.getsockname()[1]})
        result = success(cli("tools", "call", entry["name"], "--args", '{"text":"done"}', "--scope", "group/reports"))
        task = result["structured_content"]["path"]
        with barrier.accept()[0] as connection:
            connection.sendall(b"1")
        completed = success(cli("tasks", task, "--wait"))["structured_content"]
        assert completed["result"] == {"characters": 4}
        publish(catalog, entry)
        rejected(cli("tasks", task), 4)
