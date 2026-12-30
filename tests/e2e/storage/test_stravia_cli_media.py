"""Live media shortcuts and generic OAuth calls through the same native client."""

from contextlib import contextmanager
import json

import pytest
import requests

from tests.common.helpers import create_scoped_project, http_request, websocket_read_json
from tests.e2e.admin.test_observation_items import _websocket_connection, _websocket_send
from tests.e2e.admin.test_stravia_cli import authorize, cli  # noqa: F401
from tests.e2e.admin.test_stravia_cli_files import Relay
from tests.e2e.admin.test_stravia_cli_resources import loopback
from tests.e2e.admin.test_stravia_cli_tools import rejected, success
from tests.e2e.storage.test_cli_files import audio
from tests.e2e.storage.test_cost_and_billing import admin
from tests.e2e.storage.test_omp_client import _encoded, _png, gateway, tools, upstream  # noqa: F401

pytestmark = [pytest.mark.e2e, pytest.mark.storage]


def generate(kind, model, **inputs):
    return ("tools", "call", "StraviaGenerate", "--args",
            json.dumps({"type": kind, "model": model, "input": inputs}))


def test_sqlite_image_shortcut_matches_generic_generation_and_ordered_edit(cli, gateway, tools, upstream, tmp_path):
    project = create_scoped_project(gateway["admin"], gateway["auth"], [tools["Studio"]])
    submitted = []

    class Capture(Relay):
        base = gateway["admin"]

        def do_POST(self):
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.path.endswith("/tools/StraviaGenerate"):
                if self.headers["Content-Type"] == "application/vnd.stravia.tool-files":
                    metadata = body[4:4 + int.from_bytes(body[:4], "big")]
                else:
                    metadata = body
                submitted.append(json.loads(metadata)["arguments"])
            self.reply(self.forward(body))

    with loopback(Capture) as instance:
        authorize(cli, gateway, project, instance=instance)
        compare_images(cli, project, upstream, tmp_path)
    assert [args["model"] for args in submitted] == ["Studio"] * 4


def compare_images(cli, project, upstream, tmp_path):
    paths = success(cli("commands", "--all"))["commands"]
    assert "generate image" in paths and "generate speech" not in paths
    help_text = cli("generate", "image", "--help").stdout
    assert "Studio" in help_text and "Draw" not in help_text and "--voice" not in help_text
    assert all(flag in help_text for flag in ("--model", "--file", "--output", "--wait", "--background", "16:9"))
    assert not upstream.images

    repo = tmp_path / "repo"
    (repo / "b.png").write_bytes(_png(20))
    (repo / "a.png").write_bytes(_png(10))
    for prompt, refs in (("create", []), ("edit", ["b.png", "a.png"])):
        dest = repo / f"{prompt}.png"
        files = [part for name in refs for part in ("--file", name)]
        saved = success(cli("generate", "image", prompt, "--model", "Studio", "--aspect-ratio", "16:9",
                            "--resolution", "2K", "--background", "opaque", *files, "--wait", "--output", dest))
        assert saved["project_id"] == project and saved["path"].startswith("stravia://artifacts/")
        assert dest.read_bytes() == _png(255)
        generic = generate("image", "Studio", prompt=prompt, aspect_ratio="16:9", resolution="2K",
                           background="opaque", reference_images=[None] * len(refs))
        slots = [part for i, name in enumerate(refs) for part in ("--file", f"/input/reference_images/{i}={name}")]
        result = success(cli(*generic, *slots))["structured_content"]
        for i, path in enumerate((saved["path"], result["path"])):
            copy = repo / f"{prompt}-{i}.png"
            success(cli("download", path, "--output", copy))
            assert copy.read_bytes() == dest.read_bytes()
        shortcut, generic = upstream.images[-2:]
        assert shortcut == generic and shortcut["prompt"] == prompt
        assert [item["bytes"] for item in shortcut["references"]] == ([_encoded(20), _encoded(10)] if refs else [])
    assert len(upstream.images) == 4


@pytest.fixture
def speech(gateway):
    with speech_worker(gateway) as synthesize:
        yield synthesize


@contextmanager
def speech_worker(gateway):
    """A loopback TTS worker; the real Server owns routing, transfer grants and artifact storage."""
    created = admin(gateway, "POST", "workers", {"name": "speech"})
    worker = created["worker"]["id"]
    admin(gateway, "POST", f"workers/{worker}/activate")
    version = {"protocol_version": {"major": 1, "minor": 0}, "worker_software_version": "1.0.0"}
    status, enrolled = http_request("POST", gateway["proxy"] + "/worker/v1/enroll", version, {
        "Authorization": "Bearer " + created["enrollment_token"]["token"],
    })
    assert status == 200
    bearer = enrolled["worker_credential"]
    model = {"engine_id": "audio_cpp", "model_id": "kokoro", "install_state": "ready", "capabilities": {
        "supported_purposes": ["audio_speech"], "supports_speed": True, "supports_instructions": True,
        "builtin_voices": ["af_heart", "af_bella"], "default_voice": "af_heart", "sample_rate_hz": 16000,
    }}
    with _websocket_connection(gateway, bearer, "/worker/v1/ws") as ws:
        _websocket_send(ws, {"type": "hello", "data": {
            **version, "runtime_id": "speech-test", "supported_features": ["transfer_grants"], "snapshot": {
                "hardware": {"os": "linux", "arch": "x86_64", "cpu_model": "test", "cpu_cores": 4,
                             "total_memory_bytes": 2**33, "available_memory_bytes": 2**32,
                             "storage": {"runtime_root_total_bytes": 2**34, "runtime_root_available_bytes": 2**33}},
                "runtime": version, "models": [model], "available_capabilities": ["tts"],
                "capability_slots": [{"capability": "tts", "engine_id": "audio_cpp", "total_slots": 1,
                                      "used_slots": 0, "available_slots": 1, "loaded_models": ["kokoro"]}],
            },
        }})
        assert websocket_read_json(ws)["data"]["status"] == "accepted"
        admin(gateway, "POST", "models", {
            "model_id": "Voice.1", "purpose": "audio_speech", "targets": [{
                "backend_kind": "worker", "worker_id": worker, "engine_id": "audio_cpp", "model": "kokoro",
                "target_retry_budget": 0,
            }],
        })
        admin(gateway, "PUT", "projects/default/features/media-generation/speech", {
            "mode": "override", "config": {"enabled": True},
        })

        def synthesize():
            event = websocket_read_json(ws)
            while event["type"] in ("task_ack", "heartbeat", "entitlement_update"):
                event = websocket_read_json(ws)
            assert event["type"] == "task_submit"
            task = event["data"]
            assert task["model_id"] == "kokoro"
            url = gateway["proxy"] + task["transfer_grants"]["output"]["url"]
            upload = requests.put(url, data=audio(), timeout=5, headers={
                "Authorization": "Bearer " + bearer, "Content-Type": "audio/wav",
            })
            assert upload.status_code == 200
            _websocket_send(ws, {"type": "task_finished", "data": {"task_id": task["task_id"], "outcome": {
                "status": "succeeded", "usage": {"audio_duration_ms": 100}, "output": {
                    "delivery": "upload_receipt", "upload_receipt": upload.json()["upload_receipt"],
                    "content_type": "audio/wav", "size_bytes": len(audio()),
                },
            }}})
            return task["payload"]

        yield synthesize


def test_sqlite_speech_shortcut_matches_generic_synthesis(cli, gateway, tools, speech, tmp_path):
    authorize(cli, gateway)
    compare_speech(cli, speech, tmp_path)


def compare_speech(cli, speech, tmp_path):
    assert {"generate image", "generate speech"} <= set(success(cli("commands", "--all"))["commands"])
    help_text = cli("generate", "speech", "--help").stdout
    assert "Voice.1" in help_text and "Studio" not in help_text and "--file" not in help_text
    assert "Voice.1" not in cli("generate", "image", "--help").stdout
    dest = tmp_path / "speech.wav"
    message = "朗读测试"
    shortcut = ("generate", "speech", message, "--model", "Voice.1", "--voice", "af_bella",
                "--instructions", "quietly", "--format", "wav", "--output", dest)
    generic = generate("speech", "Voice.1", text=message, voice="af_bella", instructions="quietly", format="wav")
    requests_seen = []
    for i, command in enumerate((shortcut, generic)):
        with cli.running(*command) as process:
            requests_seen.append(speech())
            stdout, stderr = process.communicate(timeout=10)
            assert process.returncode == 0 and not stderr, stderr
        result = json.loads(stdout)
        path = result.get("structured_content", result)["path"]
        copy = tmp_path / f"speech-{i}.wav"
        success(cli("download", path, "--output", copy))
        assert copy.read_bytes() == dest.read_bytes() == audio()
    first, second = requests_seen
    assert first == second and first["text"] == message and first["voice"] == "af_bella"
    assert first["instructions"] == "quietly" and first["response_format"] == "wav"
    with cli.running(*generate("speech", "Voice.1", text=message, format="wav", speed=1.25)) as process:
        spoken = speech()
        stdout, stderr = process.communicate(timeout=10)
        assert process.returncode == 0 and not stderr, stderr
        assert spoken["speed"] == 1.25 and spoken["voice"] == "af_heart"
        assert json.loads(stdout)["structured_content"]["voice_used"] == "af_heart"


def test_sqlite_generation_preferences_narrow_both_discovery_and_execution(cli, gateway, tools, speech, upstream, tmp_path):
    authorize(cli, gateway)
    prefs = tmp_path / "home/.stravia-cli/config.toml"
    local = prefs
    prefs.write_text("[tools]\nimage_generation = false\n")
    image = ("generate", "image", "prompt", "--model", "Studio")
    say = ("generate", "speech", "message", "--model", "Voice.1")
    for kind, models, other, shortcut, generic in (
        ("speech", {"Voice.1"}, "Studio", image, generate("image", "Studio", prompt="create")),
        ("image", {"Studio", "Draw"}, "Voice.1", say, generate("speech", "Voice.1", text="speak")),
    ):
        if kind == "image":
            local.write_text("[tools]\nimage_generation = true\nspeech_generation = false\ntasks = false\n")
        paths = [p for p in success(cli("commands", "--all"))["commands"] if p.startswith("generate ")]
        assert paths == ["generate " + kind]
        description = success(cli("tools", "describe", "StraviaGenerate"))["tool"]
        assert description in success(cli("tools", "list"))["tools"]
        assert set(description["input_schema"]["properties"]["model"]["enum"]) == models
        assert other not in description["description"]
        # Another subcommand is still available: the hidden one is no longer valid syntax.
        rejected(cli(*shortcut), 2)
        rejected(cli(*generic), 4)
    assert "--wait" not in cli("generate", "image", "--help").stdout
    rejected(cli(*image, "--wait=30"), 4)
    assert not upstream.images
    success(cli(*image))
    admin(gateway, "PUT", "projects/default/features/media-generation/image", {
        "mode": "override", "config": {"enabled": False},
    })
    assert not any(p.startswith("generate ") for p in success(cli("commands", "--all"))["commands"])
    rejected(cli(*image), 4)
    rejected(cli(*generate("image", "Studio", prompt="disabled")), 4)
    assert [request["prompt"] for request in upstream.images] == ["prompt"]


def test_sqlite_generation_rechecks_model_and_limits_without_fallback(cli, gateway, tools, speech, upstream, tmp_path):
    class Retire(Relay):
        base = gateway["admin"]

        def do_POST(self):
            if self.path.endswith("/tools/StraviaGenerate"):
                # Remove the chosen Route between the live help lookup and the paid request.
                admin(gateway, "DELETE", "models/Studio")
            super().do_POST()

    image = ("generate", "image", "create")
    with loopback(Retire) as instance:
        authorize(cli, gateway, instance=instance)
        assert "Studio" in cli("generate", "image", "--help").stdout
        rejected(cli(*image, "--model", "Studio"), 1)
    authorize(cli, gateway)
    help_text = cli("generate", "image", "--help").stdout
    assert "Draw" in help_text and "Studio" not in help_text
    rejected(cli(*generate("image", "Studio", prompt="create")), 1)
    rejected(cli(*image), 2)
    rejected(cli(*image, "--model", "Draw", "--aspect-ratio", "invalid"), 1)
    rejected(cli(*image, "--model", "Voice.1"), 1)
    (tmp_path / "repo/source.png").write_bytes(_png(1))
    rejected(cli(*image, "--model", "Draw", "--file", "source.png"), 1)
    rejected(cli(*image, "--model", "Draw", *(["--file", "source.png"] * 17)), 2)
    rejected(cli("generate", "speech", "x" * 4097, "--model", "Voice.1"), 1)
    rejected(cli("generate", "speech", "audio", "--model", "Voice.1", "--format", "pcm"), 1)
    rejected(cli(*generate("speech", "Voice.1", text="audio", speed=4.1)), 1)
    (tmp_path / "home/.stravia-cli/config.toml").write_text("[tools]\nStraviaRead = false\n")
    for kind in ("speech", "image"):
        help_text = cli("generate", kind, "--help").stdout
        assert "--model" in help_text and "--output" not in help_text and "--wait" not in help_text
    rejected(cli(*image, "--model", "Draw", "--output", "unused.png"), 2)
    rejected(cli(*image, "--model", "Draw", "--wait"), 4)
    assert not upstream.images


@pytest.mark.parametrize("change", ["expire", "rotate", "replace"])
def test_sqlite_generation_revalidates_login_before_download(cli, gateway, tools, upstream, tmp_path, change):
    from tests.e2e.admin.test_cli_session import devices
    from tests.e2e.admin.test_stravia_cli import advance_idle

    output = tmp_path / "delivered.png"
    posts = []
    references = []

    class BeforeDownload(Relay):
        base = gateway["admin"]

        def do_POST(self):
            if "/tools/" not in self.path:
                return super().do_POST()
            response = self.forward(self.rfile.read(int(self.headers["Content-Length"])))
            posts.append(self.path.rsplit("/", 1)[1])
            if posts[-1] == "StraviaGenerate":
                references.append(response.json()["structured_content"]["path"])
                if change == "replace":
                    authorize(cli, gateway, instance=instance)
                else:
                    device, = devices(gateway)
                    advance_idle(gateway, device, 1)
                    if change == "rotate":
                        success(cli("status"))
            self.reply(response)

    with loopback(BeforeDownload) as instance:
        authorize(cli, gateway, instance=instance)
        result = cli("generate", "image", "once", "--model", "Studio", "--output", output)
        reference, = references
        if change == "replace":
            rejected(result, 1)
            assert reference in result.stderr and not output.exists() and posts == ["StraviaGenerate"]
            success(cli("download", reference, "--output", output))
        else:
            assert success(result)["path"] == reference
        assert output.read_bytes() == _png(255)
        assert posts == ["StraviaGenerate", "StraviaRead"]
        assert [request["prompt"] for request in upstream.images] == ["once"]


def test_sqlite_generation_failures_never_replay_and_keep_delivered_references(cli, gateway, tools, upstream, tmp_path):
    path = tmp_path / "existing.png"
    path.write_bytes(b"keep")
    calls = []

    class Drop(Relay):
        base = gateway["admin"]

        def do_POST(self):
            if "/tools/" not in self.path:
                return super().do_POST()
            body = self.rfile.read(int(self.headers["Content-Length"]))
            response = self.forward(body)
            calls.append(self.path.rsplit("/", 1)[1])
            if calls[-1] != drop:
                self.reply(response)
            else:
                self.close_connection = True

    with loopback(Drop) as instance:
        authorize(cli, gateway, instance=instance)
        args = ("--model", "Studio", "--output", path)
        drop = None
        failure = cli("generate", "image", "empty", *args)
        rejected(failure, 1)
        assert "invalid_generation_output" in failure.stderr
        drop = "StraviaGenerate"
        lost = cli("generate", "image", "lost", *args)
        rejected(lost, 1)
        assert "unknown" in lost.stderr and "stravia://" not in lost.stderr
        for drop, prompt in (("StraviaRead", "interrupted"), (None, "exists")):
            failed = cli("generate", "image", prompt, *args)
            rejected(failed, 1)
            reference, = [s for s in failed.stderr.split() if s.startswith("stravia://artifacts/")]
            assert "http://" not in failed.stderr and path.read_bytes() == b"keep"
            drop = None
            copy = tmp_path / f"{prompt}.png"
            success(cli("download", reference, "--output", copy))
            assert copy.read_bytes() == _png(255)
    assert calls == ["StraviaGenerate"] * 2 + ["StraviaGenerate", "StraviaRead", "StraviaRead"] * 2
    assert [request["prompt"] for request in upstream.images] == ["empty", "lost", "interrupted", "exists"]
