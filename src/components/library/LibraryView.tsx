import { useCallback, useEffect, useRef, useState } from "react";
import { ask } from "@tauri-apps/plugin-dialog";
import {
  ArchiveQuery,
  ArchiveSummary,
  TagCategory,
  addTag,
  addTagToArchives,
  listArchivePage,
  openInViewer,
  removeTag,
  removeTagFromArchives,
  regenerateThumbnail,
  isConvertible,
  setPackageImage,
  setFavorite,
  unmanageArchives,
} from "../../lib/library";
import { ArchiveCard } from "./ArchiveCard";
import { ArchiveDetail } from "./ArchiveDetail";
import { ConvertDialog, ConvertResult } from "./ConvertDialog";
import { SelectionDetail } from "./SelectionDetail";

type Props = {
  query: ArchiveQuery;
  version: number;
  isFiltered: boolean;
  importBusy: boolean;
  onMutated: () => void;
  activeTagIds: number[];
  onToggleTagFilter: (tagId: number) => void;
  onError: (message: string | null) => void;
  onCountChange: (count: number | null) => void;
  onConvertingChange: (busy: boolean) => void;
  onConvertComplete: (filename: string, result: ConvertResult) => void;
  highlightedArchiveIds: Set<string>;
};

export function LibraryView({
  query,
  version,
  isFiltered,
  importBusy,
  onMutated,
  activeTagIds,
  onToggleTagFilter,
  onError,
  onCountChange,
  onConvertingChange,
  onConvertComplete,
  highlightedArchiveIds,
}: Props) {
  const [archives, setArchives] = useState<ArchiveSummary[] | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [hasMore, setHasMore] = useState(true);
  const [loadMoreError, setLoadMoreError] = useState<string | null>(null);
  const loadMoreRef = useRef<HTMLDivElement | null>(null);
  const loadingMoreRef = useRef(false);
  const loadGenerationRef = useRef(0);
  const totalCountRef = useRef(0);
  useEffect(() => {
    if (archives === null) onCountChange(null);
  }, [archives, onCountChange]);
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [convertingQueue, setConvertingQueue] = useState<ArchiveSummary[]>([]);
  const [bulkBusy, setBulkBusy] = useState(false);
  const selectionAnchor = useRef<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    const generation = loadGenerationRef.current + 1;
    loadGenerationRef.current = generation;
    loadingMoreRef.current = false;
    setLoadingMore(false);
    setLoadMoreError(null);
    setHasMore(true);
    setArchives(null);
    listArchivePage(query, 0)
      .then((page) => {
        if (!cancelled) {
          setArchives(page.items);
          totalCountRef.current = page.total;
          onCountChange(page.total);
          setHasMore(page.items.length < page.total);
          const visibleIds = new Set(
            page.items.map((archive) => archive.archiveId),
          );
          setSelectedIds((current) => current.filter((id) => visibleIds.has(id)));
        }
      })
      .catch((reason: unknown) => {
        if (!cancelled) {
          onError(`アーカイブ一覧を読み込めませんでした: ${String(reason)}`);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [query, version, onError]);

  const loadNextPage = useCallback(async () => {
    if (
      !archives ||
      !hasMore ||
      loadingMoreRef.current ||
      archives.length === 0
    ) {
      return;
    }
    const generation = loadGenerationRef.current;
    loadingMoreRef.current = true;
    setLoadingMore(true);
    setLoadMoreError(null);
    try {
      const page = await listArchivePage(query, archives.length);
      if (loadGenerationRef.current !== generation) return;
      setArchives((current) => {
        if (!current) return page.items;
        const knownIds = new Set(current.map((archive) => archive.archiveId));
        return [
          ...current,
          ...page.items.filter((archive) => !knownIds.has(archive.archiveId)),
        ];
      });
      setHasMore(archives.length + page.items.length < page.total);
    } catch (reason) {
      if (loadGenerationRef.current === generation) {
        const message = `アーカイブ一覧の続きを読み込めませんでした: ${String(reason)}`;
        setLoadMoreError(message);
        onError(message);
      }
    } finally {
      if (loadGenerationRef.current === generation) {
        loadingMoreRef.current = false;
        setLoadingMore(false);
      }
    }
  }, [archives, hasMore, onError, query]);

  useEffect(() => {
    const target = loadMoreRef.current;
    if (!target || !hasMore || !archives) return;
    const scrollRoot = target.closest<HTMLElement>(".overflow-y-auto");
    const checkPosition = () => {
      const targetRect = target.getBoundingClientRect();
      const bottom = scrollRoot
        ? scrollRoot.getBoundingClientRect().bottom
        : window.innerHeight;
      if (targetRect.top <= bottom + 400) {
        void loadNextPage();
      }
    };
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries[0]?.isIntersecting) {
          void loadNextPage();
        }
      },
      { rootMargin: "400px 0px" },
    );
    observer.observe(target);
    scrollRoot?.addEventListener("scroll", checkPosition, { passive: true });
    window.addEventListener("resize", checkPosition);
    return () => {
      observer.disconnect();
      scrollRoot?.removeEventListener("scroll", checkPosition);
      window.removeEventListener("resize", checkPosition);
    };
  }, [archives, hasMore, loadNextPage]);

  const mutate = useCallback(
    async (action: () => Promise<unknown>, failure: string) => {
      try {
        await action();
        onError(null);
        onMutated();
      } catch (reason) {
        onError(`${failure}: ${String(reason)}`);
      }
    },
    [onError, onMutated],
  );

  const openArchive = async (archive: ArchiveSummary) => {
    try {
      await openInViewer(archive.archiveId);
      onError(null);
      if (query.sortBy === "readCount" || query.sortBy === "lastReadAt") {
        onMutated();
        return;
      }
      setArchives((current) =>
        current?.map((candidate) =>
          candidate.archiveId === archive.archiveId
            ? {
                ...candidate,
                lastReadAt: new Date().toISOString(),
                readCount: candidate.readCount + 1,
                revision: candidate.revision + 1,
              }
            : candidate,
        ) ?? null,
      );
    } catch (reason) {
      onError(
        `ビューアー起動または読書履歴の更新に失敗しました: ${String(reason)}`,
      );
    }
  };

  const toggleFavorite = async (archive: ArchiveSummary) => {
    const nextFavorite = !archive.isFavorite;
    try {
      await setFavorite(archive, nextFavorite);
      onError(null);
      if (query.favoritesOnly && !nextFavorite) {
        setArchives((current) =>
          current?.filter(
            (candidate) => candidate.archiveId !== archive.archiveId,
          ) ?? null,
        );
        setSelectedIds((current) =>
          current.filter((archiveId) => archiveId !== archive.archiveId),
        );
        totalCountRef.current = Math.max(0, totalCountRef.current - 1);
        onCountChange(totalCountRef.current);
      } else {
        setArchives((current) =>
          current?.map((candidate) =>
            candidate.archiveId === archive.archiveId
              ? {
                  ...candidate,
                  isFavorite: nextFavorite,
                  revision: candidate.revision + 1,
                }
              : candidate,
          ) ?? null,
        );
      }
    } catch (reason) {
      onError(`お気に入りを更新できませんでした: ${String(reason)}`);
    }
  };

  const selectArchive = (archiveId: string, additive: boolean, range: boolean) => {
    if (bulkBusy) return;
    if (range && archives) {
      const anchorIndex = archives.findIndex(
        (archive) => archive.archiveId === selectionAnchor.current,
      );
      const targetIndex = archives.findIndex((archive) => archive.archiveId === archiveId);
      if (anchorIndex >= 0 && targetIndex >= 0) {
        const [start, end] = [anchorIndex, targetIndex].sort((a, b) => a - b);
        const rangeIds = archives
          .slice(start, end + 1)
          .map((archive) => archive.archiveId);
        setSelectedIds((current) => [...new Set([...current, ...rangeIds])]);
        return;
      }
    }

    if (additive) {
      setSelectedIds((current) =>
        current.includes(archiveId)
          ? current.filter((id) => id !== archiveId)
          : [...current, archiveId],
      );
    } else {
      setSelectedIds([archiveId]);
    }
    selectionAnchor.current = archiveId;
  };

  const selected = archives?.filter((archive) => selectedIds.includes(archive.archiveId)) ?? [];

  const runBulk = async (
    targets: ArchiveSummary[],
    action: (archive: ArchiveSummary) => Promise<unknown>,
    failure: string,
  ): Promise<boolean> => {
    setBulkBusy(true);
    let succeeded = 0;
    let firstFailure: string | null = null;
    try {
      for (const archive of targets) {
        try {
          await action(archive);
          succeeded += 1;
        } catch (reason) {
          firstFailure ??= `${archive.filename}: ${String(reason)}`;
        }
      }
      if (succeeded > 0) onMutated();
      onError(
        firstFailure
          ? `${failure}（${succeeded}/${targets.length}件成功）: ${firstFailure}`
          : null,
      );
      return firstFailure === null;
    } finally {
      setBulkBusy(false);
    }
  };

  const runBulkTag = async (
    action: () => Promise<unknown>,
    failure: string,
  ): Promise<boolean> => {
    if (bulkBusy) return false;
    setBulkBusy(true);
    try {
      await action();
      onMutated();
      onError(null);
      return true;
    } catch (reason) {
      onError(`${failure}: ${String(reason)}`);
      return false;
    } finally {
      setBulkBusy(false);
    }
  };

  const addTagToSelection = async (category: TagCategory, name: string) => {
    return runBulkTag(
      () =>
        addTagToArchives(selected, category, name),
      "選択作品へのタグ追加に失敗しました",
    );
  };

  const removeTagFromSelection = (tagId: number) => {
    const targets = selected.filter((archive) =>
      archive.tags.some((tag) => tag.id === tagId),
    );
    const tag = targets[0]?.tags.find((candidate) => candidate.id === tagId);
    if (!tag) return;
    void runBulkTag(
      () => removeTagFromArchives(targets, tag),
      "選択作品からタグを外せませんでした",
    );
  };

  const toggleFavoritesForSelection = () => {
    const nextFavorite = selected.some((archive) => !archive.isFavorite);
    void runBulk(
      selected,
      (archive) => setFavorite(archive, nextFavorite),
      "選択作品のお気に入りを更新できませんでした",
    );
  };

  const unmanageSelection = async () => {
    if (bulkBusy || selected.length === 0) return;
    setBulkBusy(true);
    try {
      const count = selected.length;
      const confirmed = await ask(
        `${count}件のアーカイブをダウンロードフォルダへ移動し、管理リポジトリから削除します。サムネイルとタグ付けも削除され、他の作品で使われないタグは一覧から削除されます。続行しますか？`,
        { title: "管理対象外にしますか？", kind: "warning" },
      );
      if (!confirmed) return;

      const summary = await unmanageArchives(
        selected.map((archive) => archive.archiveId),
      );
      if (summary.moved > 0) onMutated();
      const details = [
        summary.moved > 0 ? `${summary.moved}件を移動しました。` : null,
        summary.failed > 0
          ? `${summary.failed}件は移動できませんでした: ${summary.failures.join(" / ")}`
          : null,
        summary.warnings.length > 0
          ? `後処理に注意が必要です: ${summary.warnings.join(" / ")}`
          : null,
      ]
        .filter((message) => message !== null)
        .join(" ");
      onError(summary.failed > 0 || summary.warnings.length > 0 ? details : null);
    } catch (reason) {
      onError(`管理対象外への移動に失敗しました: ${String(reason)}`);
    } finally {
      setBulkBusy(false);
    }
  };

  const startConversion = () => {
    if (importBusy) return;
    setConvertingQueue(selected.filter((archive) => isConvertible(archive.format)));
  };

  const closeConversion = () => {
    setConvertingQueue([]);
    onMutated();
  };

  if (archives === null) {
    return <p className="py-16 text-center text-sm text-slate-500">読み込んでいます…</p>;
  }

  if (archives.length === 0) {
    return (
      <div className="flex flex-1 flex-col items-center justify-center rounded-2xl border border-dashed border-white/[0.09] bg-white/[0.012] px-6 py-16 text-center">
        <div className="mb-6 grid size-[68px] place-items-center rounded-2xl border border-violet-300/10 bg-violet-300/[0.06] text-3xl text-violet-200/80">
          ◫
        </div>
        <h3 className="text-base font-medium text-slate-200">
          {isFiltered ? "条件に合うアーカイブがありません" : "コレクションはまだ空です"}
        </h3>
        <p className="mt-2 max-w-sm text-sm leading-6 text-slate-500">
          {isFiltered
            ? "検索語やフィルターを変更してください。"
            : "「アーカイブを選択」またはウィンドウへのドラッグ＆ドロップで作品を追加できます。"}
        </p>
      </div>
    );
  }

  return (
    <>
      <ul className="grid grid-cols-[repeat(auto-fill,minmax(150px,1fr))] gap-4">
        {archives.map((archive) => (
          <li key={archive.archiveId}>
            <ArchiveCard
              archive={archive}
              highlighted={highlightedArchiveIds.has(archive.archiveId)}
              onSelect={(additive, range) =>
                selectArchive(archive.archiveId, additive, range)
              }
              onOpen={() =>
                void openArchive(archive)
              }
              onToggleFavorite={() => void toggleFavorite(archive)}
              selected={selectedIds.includes(archive.archiveId)}
            />
          </li>
        ))}
      </ul>
      {hasMore && (
        <div
          aria-label="追加のアーカイブを読み込む"
          className="h-12"
          ref={loadMoreRef}
        >
          {loadingMore && (
            <p className="py-3 text-center text-xs text-slate-500">読み込み中…</p>
          )}
          {!loadingMore && loadMoreError && (
            <div className="flex items-center justify-center py-2">
              <button
                className="rounded-lg border border-white/10 px-3 py-1.5 text-xs text-slate-300 transition hover:bg-white/5"
                onClick={() => void loadNextPage()}
                type="button"
              >
                続きを再読み込み
              </button>
            </div>
          )}
        </div>
      )}
      {selected.length === 1 && (
        <ArchiveDetail
          archive={selected[0]}
          activeTagIds={activeTagIds}
          onToggleTagFilter={onToggleTagFilter}
          onOpen={() =>
            void openArchive(selected[0])
          }
          onAddTag={(category: TagCategory, name: string) =>
            mutate(
              () => addTag(selected[0], category, name),
              "タグを追加できませんでした",
            )
          }
          onClose={() => setSelectedIds([])}
          importBusy={importBusy}
          onConvert={() => startConversion()}
          onUnmanage={() => void unmanageSelection()}
          unmanageBusy={bulkBusy}
          onRemoveTag={(tagId) =>
            mutate(
              () => {
                const tag = selected[0].tags.find(
                  (candidate) => candidate.id === tagId,
                );
                return tag
                  ? removeTag(selected[0], tag)
                  : Promise.reject("タグが見つかりません。");
              },
              "タグを外せませんでした",
            )
          }
          onRegenerateCover={(entryName) =>
            mutate(
              () => regenerateThumbnail(selected[0].archiveId, entryName),
              "表紙を作り直せませんでした",
            )
          }
          onSetPackageImage={(path) =>
            mutate(
              () => setPackageImage(selected[0].archiveId, path),
              "パッケージ画像を設定できませんでした",
            )
          }
          onToggleFavorite={() => void toggleFavorite(selected[0])}
        />
      )}
      {selected.length > 1 && (
        <SelectionDetail
          archives={selected}
          busy={bulkBusy}
          importBusy={importBusy}
          onAddTag={addTagToSelection}
          onClose={() => setSelectedIds([])}
          onConvert={startConversion}
          onFavorite={toggleFavoritesForSelection}
          onRemoveTag={removeTagFromSelection}
          onUnmanage={() => void unmanageSelection()}
        />
      )}
      {convertingQueue.length > 0 && (
        <ConvertDialog
          archives={convertingQueue}
          onBusyChange={onConvertingChange}
          onClose={closeConversion}
          onComplete={(archive, result) =>
            onConvertComplete(archive.filename, result)
          }
        />
      )}
    </>
  );
}
