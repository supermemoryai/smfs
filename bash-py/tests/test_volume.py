from __future__ import annotations

from unittest.mock import AsyncMock, MagicMock

import pytest

from supermemory_bash._volume import (
    PROFILE_HEADER,
    SupermemoryVolume,
    format_profile,
)


def _make_volume(client: MagicMock | None = None) -> SupermemoryVolume:
    c = client or MagicMock()
    return SupermemoryVolume(c, "test-ns")


def test_is_reserved_path_true_for_profile_md() -> None:
    v = _make_volume()
    assert v.is_reserved_path("/profile.md") is True


def test_is_reserved_path_false_for_subpath() -> None:
    v = _make_volume()
    assert v.is_reserved_path("/sub/profile.md") is False


def test_is_reserved_path_false_for_other_files() -> None:
    v = _make_volume()
    assert v.is_reserved_path("/notes/foo.md") is False


def test_format_profile_with_static_and_dynamic() -> None:
    body = format_profile(
        {"profile": {"static": ["fact A", "fact B"], "dynamic": ["context X"]}}
    )
    assert PROFILE_HEADER in body
    assert "## Core Knowledge" in body
    assert "- fact A" in body
    assert "- fact B" in body
    assert "## Recent Context" in body
    assert "- context X" in body


def test_format_profile_empty_response() -> None:
    body = format_profile({"profile": {"static": [], "dynamic": []}})
    assert PROFILE_HEADER in body
    assert "no memories extracted yet" in body


def test_format_profile_handles_missing_keys() -> None:
    body = format_profile({})
    assert "no memories extracted yet" in body


@pytest.mark.asyncio
async def test_fetch_profile_calls_client_and_caches() -> None:
    client = MagicMock()
    client.profile = AsyncMock(
        return_value={"profile": {"static": ["s1"], "dynamic": ["d1"]}}
    )
    v = _make_volume(client)
    body = await v.fetch_profile()
    assert "- s1" in body and "- d1" in body
    # Second call should hit cache, not re-call client
    body2 = await v.fetch_profile()
    assert body2 == body
    assert client.profile.await_count == 1


@pytest.mark.asyncio
async def test_get_doc_returns_profile_for_reserved_path() -> None:
    client = MagicMock()
    client.profile = AsyncMock(
        return_value={"profile": {"static": ["fact"], "dynamic": []}}
    )
    v = _make_volume(client)
    result = await v.get_doc("/profile.md")
    assert result is not None
    assert result.id == "virtual:profile"
    assert result.virtual is True
    assert "- fact" in result.content


@pytest.mark.asyncio
async def test_stat_doc_returns_synthetic_stat_for_profile() -> None:
    client = MagicMock()
    client.profile = AsyncMock(
        return_value={"profile": {"static": ["fact"], "dynamic": []}}
    )
    v = _make_volume(client)
    stat = await v.stat_doc("/profile.md")
    assert stat is not None
    assert stat.is_file is True
    assert stat.is_directory is False
    assert stat.size > 0
    assert stat.status == "done"


@pytest.mark.asyncio
async def test_remove_by_prefix_keeps_paths_when_server_reports_per_doc_errors() -> None:
    client = MagicMock()
    client.documents_delete_bulk = AsyncMock(return_value={
        "deletedCount": 1,
        "errors": [{"id": "doc-failed", "error": "still in use"}],
    })
    v = _make_volume(client)
    v.path_index.insert("/keep.md", "doc-failed")
    v.path_index.insert("/gone.md", "doc-ok")
    result = await v.remove_by_prefix("/")
    assert v.path_index.is_file("/keep.md"), v.path_index.paths()
    assert not v.path_index.is_file("/gone.md"), v.path_index.paths()
    assert len(result.errors) == 1


# ─── API v5: partial deletes and brand-new namespaces ───────────────────────

import httpx  # noqa: E402

from supermemory_bash._client import SupermemoryClient  # noqa: E402


def _http_error(status: int, text: str = "") -> httpx.HTTPStatusError:
    request = httpx.Request("PATCH", "https://api.test/ns/fresh")
    return httpx.HTTPStatusError(
        f"{status}: {text}", request=request, response=httpx.Response(status, request=request)
    )


@pytest.mark.asyncio
async def test_bulk_delete_reports_earlier_batches_when_a_later_batch_fails() -> None:
    client = SupermemoryClient("test-key", "https://api.test")
    calls: list[list[str]] = []

    async def fake_request(method: str, path: str, **kwargs: object) -> dict[str, object]:
        ids = kwargs["json"]["ids"]  # type: ignore[index]
        calls.append(ids)
        if len(calls) == 2:
            raise _http_error(500, "boom")
        return {"count": len(ids), "errors": []}

    client._request = fake_request  # type: ignore[method-assign]
    ids = [f"doc-{i}" for i in range(101)]
    result = await client.documents_delete_bulk("ns", {"ids": ids})
    await client.close()

    assert [len(batch) for batch in calls] == [100, 1]
    assert result["deletedCount"] == 100
    assert [error["id"] for error in result["errors"]] == ["doc-100"]


@pytest.mark.asyncio
async def test_remove_by_prefix_evicts_deleted_files_when_a_batch_fails() -> None:
    client = MagicMock()
    client.documents_delete_bulk = AsyncMock(return_value={
        "deletedCount": 1,
        "errors": [{"id": "doc-kept", "error": "500: boom"}],
    })
    v = _make_volume(client)
    v.path_index.insert("/notes/gone.md", "doc-gone")
    v.path_index.insert("/notes/kept.md", "doc-kept")
    v.cache.set("/notes/gone.md", "deleted on the server", "done")

    result = await v.remove_by_prefix("/notes/")

    assert result.deleted == 1
    assert len(result.errors) == 1
    assert not v.path_index.is_file("/notes/gone.md")
    assert v.cache.get("/notes/gone.md") is None
    assert v.path_index.is_file("/notes/kept.md")


@pytest.mark.asyncio
async def test_remove_everything_keeps_a_failed_doc_whose_id_contains_a_colon() -> None:
    client = MagicMock()
    client.documents_list = AsyncMock(return_value={
        "memories": [
            {"id": "ticket:17", "filepath": "/kept.md", "status": "done"},
            {"id": "ticket:18", "filepath": "/gone.md", "status": "done"},
        ],
        "pagination": {"totalPages": 1},
    })
    client.documents_delete_bulk = AsyncMock(return_value={
        "deletedCount": 1,
        "errors": [{"id": "ticket:17", "error": "Document is locked"}],
    })
    v = _make_volume(client)
    v.path_index.insert("/kept.md", "ticket:17")
    v.path_index.insert("/gone.md", "ticket:18")

    result = await v.remove_by_prefix("")

    assert result.deleted == 1
    assert v.path_index.is_file("/kept.md"), v.path_index.paths()
    assert not v.path_index.is_file("/gone.md"), v.path_index.paths()


@pytest.mark.asyncio
async def test_memory_paths_on_a_new_namespace_are_stored_after_the_first_write() -> None:
    client = MagicMock()
    client.update_namespace = AsyncMock(side_effect=[_http_error(404, "Namespace not found"), {}])
    client.documents_add = AsyncMock(return_value={"id": "doc-1", "status": "queued"})
    v = SupermemoryVolume(client, "fresh")

    await v.configure_memory_paths(["/notes/"])
    assert client.update_namespace.await_count == 1

    await v.add_doc("/notes/a.md", "hello")
    sent = client.documents_add.await_args.args[1]
    assert sent["taskType"] == "memory"
    assert client.update_namespace.await_count == 2
    assert client.update_namespace.await_args.args == (
        "fresh", {"memoryFilesystemPaths": ["/notes/"]},
    )

    # Stored now: later files leave classification to the server again.
    await v.add_doc("/notes/b.md", "world")
    assert "taskType" not in client.documents_add.await_args.args[1]
    assert client.update_namespace.await_count == 2


@pytest.mark.asyncio
async def test_pending_memory_paths_mark_other_files_storage_only() -> None:
    client = MagicMock()
    client.update_namespace = AsyncMock(side_effect=_http_error(404, "Namespace not found"))
    client.documents_add = AsyncMock(return_value={"id": "doc-1", "status": "queued"})
    v = SupermemoryVolume(client, "fresh")

    await v.configure_memory_paths(["/notes/", "/journal.md"])
    await v.add_doc("/other/c.md", "plain")
    assert client.documents_add.await_args.args[1]["taskType"] == "superrag"


@pytest.mark.asyncio
async def test_configure_memory_paths_still_reports_other_failures() -> None:
    client = MagicMock()
    client.update_namespace = AsyncMock(side_effect=_http_error(500, "boom"))
    v = SupermemoryVolume(client, "ns")
    with pytest.raises(Exception, match="configure_memory_paths"):
        await v.configure_memory_paths(["/notes/"])


# ─── create_bash takes the namespace positionally or by keyword ───────────

from supermemory_bash import create_bash  # noqa: E402


@pytest.mark.asyncio
async def test_create_bash_accepts_namespace_positionally_and_by_keyword() -> None:
    by_position = await create_bash("key", "team-a", eager_load=False)
    by_keyword = await create_bash("key", namespace="team-a", eager_load=False)
    assert by_position.volume.namespace == "team-a"
    assert by_keyword.volume.namespace == "team-a"


@pytest.mark.asyncio
async def test_create_bash_requires_a_namespace() -> None:
    with pytest.raises(ValueError, match="namespace is required"):
        await create_bash("key", "", eager_load=False)


# ─── v5 returns `content: null` until a document's first processing pass ───


def _queued_then_done_client() -> MagicMock:
    def doc(content: str | None, status: str) -> dict[str, object]:
        return {
            "memories": [{
                "id": "doc-q", "filepath": "/q.md", "content": content,
                "status": status, "updatedAt": "2026-01-01T00:00:00.000Z",
            }],
            "pagination": {"totalPages": 1},
        }

    client = MagicMock()
    client.documents_list = AsyncMock(
        side_effect=[doc(None, "queued"), doc("ready now", "done"), doc("ready now", "done")]
    )
    return client


@pytest.mark.asyncio
async def test_get_doc_on_a_queued_document_reads_empty_and_is_not_cached() -> None:
    client = _queued_then_done_client()
    v = _make_volume(client)
    first = await v.get_doc("/q.md")
    assert first is not None and first.content == "" and first.status == "processing"
    second = await v.get_doc("/q.md")
    assert second is not None and second.content == "ready now"
    assert client.documents_list.await_count == 2


@pytest.mark.asyncio
async def test_stat_doc_on_a_queued_document_reports_size_zero() -> None:
    client = _queued_then_done_client()
    v = _make_volume(client)
    first = await v.stat_doc("/q.md")
    assert first is not None and first.size == 0
    second = await v.stat_doc("/q.md")
    assert second is not None and second.size == len("ready now")
    assert client.documents_list.await_count == 2


@pytest.mark.asyncio
async def test_search_keeps_the_pre_v5_similarity_cutoff() -> None:
    client = MagicMock()
    client.search_memories = AsyncMock(return_value={"results": []})
    v = _make_volume(client)
    await v.search("anything")
    assert client.search_memories.await_args.args[1]["threshold"] == 0.6


# The path index only holds files this session has seen. With
# `eager_load=False`, a file made earlier (or by another writer) is unknown
# to it, so the first write goes out as a create and the server answers 409.
def _listing(doc_id: str, filepath: str) -> dict[str, object]:
    return {
        "memories": [{"id": doc_id, "filepath": filepath, "status": "done"}],
        "pagination": {"totalPages": 1},
    }


@pytest.mark.asyncio
async def test_add_doc_overwrites_a_file_the_session_has_not_seen() -> None:
    client = MagicMock()
    client.documents_add = AsyncMock(side_effect=_http_error(409, "filepath_collision"))
    client.documents_update = AsyncMock(return_value={"id": "doc-old", "status": "queued"})
    client.documents_list = AsyncMock(return_value=_listing("doc-old", "/notes/a.md"))
    v = _make_volume(client)

    doc_id, _ = await v.add_doc("/notes/a.md", "new text")

    assert doc_id == "doc-old"
    assert client.documents_add.await_count == 1
    client.documents_update.assert_awaited_once_with(
        "test-ns", "doc-old", {"content": "new text", "filepath": "/notes/a.md"}
    )
    assert v.path_index.resolve("/notes/a.md") == "doc-old"
    cached = v.cache.get("/notes/a.md")
    assert cached is not None and cached.content == "new text"

    # The path is known now, so the next write is a plain update.
    await v.add_doc("/notes/a.md", "newer text")
    assert client.documents_add.await_count == 1
    assert client.documents_update.await_count == 2


@pytest.mark.asyncio
async def test_add_doc_still_fails_when_the_conflict_is_not_about_this_path() -> None:
    # e.g. '/notes/a.md/b.md' against an existing file '/notes/a.md'
    client = MagicMock()
    client.documents_add = AsyncMock(side_effect=_http_error(409, "filepath_collision"))
    client.documents_update = AsyncMock()
    client.documents_list = AsyncMock(
        return_value={"memories": [], "pagination": {"totalPages": 1}}
    )
    v = _make_volume(client)

    with pytest.raises(OSError, match="409"):
        await v.add_doc("/notes/a.md", "x")
    client.documents_update.assert_not_awaited()


@pytest.mark.asyncio
async def test_add_doc_does_not_look_anything_up_for_other_errors() -> None:
    client = MagicMock()
    client.documents_add = AsyncMock(side_effect=_http_error(400, "invalid filepath"))
    client.documents_list = AsyncMock()
    v = _make_volume(client)

    with pytest.raises(OSError):
        await v.add_doc("/notes/a.md", "x")
    client.documents_list.assert_not_awaited()


# The same thing through the shell, the way an agent hits it.
@pytest.mark.asyncio
async def test_shell_redirect_overwrites_a_file_the_session_has_not_seen() -> None:
    from supermemory_bash._shell import Shell

    client = MagicMock()
    client.documents_add = AsyncMock(side_effect=_http_error(409, "filepath_collision"))
    client.documents_update = AsyncMock(return_value={"id": "doc-old", "status": "queued"})
    client.documents_list = AsyncMock(return_value=_listing("doc-old", "/a.md"))
    v = _make_volume(client)

    result = await Shell(v).exec("echo updated > /a.md")

    assert result.exit_code == 0, result.stderr
    client.documents_update.assert_awaited_once()
    assert client.documents_update.await_args.args[1] == "doc-old"
