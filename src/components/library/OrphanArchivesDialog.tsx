import { useEffect, useState } from "react";
import { ask } from "@tauri-apps/plugin-dialog";
import {
  deleteOrphanArchives,
  formatFileSize,
  listOrphanArchives,
  moveOrphanArchives,
  OrphanArchive,
} from "../../lib/library";

type Props = {
  repositoryPath: string;
  onClose: () => void;
  onRefresh: (repositoryPath: string, archives: OrphanArchive[]) => void;
};

export function OrphanArchivesDialog({ repositoryPath, onClose, onRefresh }: Props) {
  const [archives, setArchives] = useState<OrphanArchive[] | null>(null);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(true);
  const [message, setMessage] = useState<string | null>(null);

  useEffect(() => {
    let active = true;
    listOrphanArchives()
      .then((items) => {
        if (active) {
          setArchives(items);
          onRefresh(repositoryPath, items);
        }
      })
      .catch((reason: unknown) => {
        if (active) setMessage(`一覧を取得できませんでした: ${String(reason)}`);
      })
      .finally(() => {
        if (active) setBusy(false);
      });
    return () => { active = false; };
  }, [repositoryPath, onRefresh]);

  async function processSelected(action: "delete" | "move") {
    const items = (archives ?? []).filter((item) => selected.has(item.relativePath));
    if (items.length === 0) return;
    setBusy(true);
    setMessage(null);
    try {
      const confirmed = await ask(
        action === "delete"
          ? `選択した ${items.length} 件を完全に削除します。ゴミ箱には移動せず、元に戻せません。内容とバックアップを確認しましたか？`
          : `選択した ${items.length} 件をダウンロードフォルダへ移動します。同名ファイルは上書きしません。よろしいですか？`,
        { title: action === "delete" ? "未登録ファイルを削除" : "未登録ファイルを移動", kind: "warning" },
      );
      if (!confirmed) return;
      const summary = action === "delete"
        ? await deleteOrphanArchives(repositoryPath, items)
        : await moveOrphanArchives(repositoryPath, items);
      setSelected(new Set());
      const result = [
        "deleted" in summary
          ? `${summary.deleted}件を削除しました。`
          : `${summary.moved}件をダウンロードフォルダへ移動しました。`,
        ...summary.failures,
      ].join("\n");
      try {
        const remaining = await listOrphanArchives();
        setArchives(remaining);
        onRefresh(repositoryPath, remaining);
        setMessage(result);
      } catch (reason) {
        setArchives(null);
        setMessage(`${result}\n一覧を更新できませんでした: ${String(reason)}`);
      }
    } catch (reason) {
      setMessage(`${action === "delete" ? "削除" : "移動"}に失敗しました: ${String(reason)}`);
    } finally {
      setBusy(false);
    }
  }

  return (
    <div aria-label="未登録ファイルの確認" aria-modal="true" className="fixed inset-0 z-[70] grid place-items-center bg-black/80 p-6" role="dialog">
      <div className="w-full max-w-2xl rounded-2xl border border-white/[0.08] bg-[#15171d] p-6 shadow-2xl">
        <h2 className="text-sm font-semibold text-slate-100">未登録ファイルの確認</h2>
        <p className="mt-2 text-xs leading-5 text-slate-300">
          DBに登録されていないファイルです。必要なデータや復旧途中のファイルが含まれる場合があります。
          ファイルマネージャーなどで内容を確認し、削除またはダウンロードフォルダへの移動を選んでください。
        </p>
        <p className="mt-2 break-all text-xs text-slate-400">リポジトリ: {repositoryPath}</p>
        <div className="mt-4 max-h-80 space-y-2 overflow-y-auto rounded-lg border border-white/[0.06] p-3">
          {archives === null ? (
            <p className="text-xs text-slate-400">{busy ? "確認中…" : "一覧を取得できませんでした。"}</p>
          ) : archives.length === 0 ? (
            <p className="text-xs text-slate-400">未登録ファイルはありません。</p>
          ) : archives.map((item) => (
            <label className="flex items-start gap-2 text-xs text-slate-200" key={item.relativePath}>
              <input
                checked={selected.has(item.relativePath)}
                disabled={busy}
                onChange={(event) => {
                  const checked = event.target.checked;
                  setSelected((current) => {
                    const next = new Set(current);
                    if (checked) next.add(item.relativePath);
                    else next.delete(item.relativePath);
                    return next;
                  });
                }}
                type="checkbox"
              />
              <span className="min-w-0 break-all">{item.relativePath} ({formatFileSize(item.fileSize)})</span>
            </label>
          ))}
        </div>
        {message && <p className="mt-3 whitespace-pre-wrap break-all text-xs text-amber-200" role="status">{message}</p>}
        <div className="mt-4 flex justify-end gap-2">
          <button className="rounded-lg border border-white/10 px-3 py-2 text-xs text-slate-200 disabled:opacity-50" disabled={busy} onClick={onClose} type="button">閉じる</button>
          <button className="rounded-lg border border-white/10 px-3 py-2 text-xs text-slate-200 disabled:opacity-50" disabled={busy || selected.size === 0} onClick={() => void processSelected("move")} type="button">
            {busy ? "処理中…" : `選択した ${selected.size} 件をダウンロードへ移動`}
          </button>
          <button className="rounded-lg bg-rose-800 px-3 py-2 text-xs text-white disabled:opacity-50" disabled={busy || selected.size === 0} onClick={() => void processSelected("delete")} type="button">
            {busy ? "処理中…" : `選択した ${selected.size} 件を削除`}
          </button>
        </div>
      </div>
    </div>
  );
}
