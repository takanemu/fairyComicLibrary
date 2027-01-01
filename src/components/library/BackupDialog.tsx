import { useEffect, useRef, useState } from "react";
import { formatFileSize } from "../../lib/library";

export type BackupProgress = {
  phase: "checking" | "database" | "copying" | "finalizing" | "deleting";
  doneFiles: number;
  totalFiles: number;
  doneBytes: number;
  totalBytes: number;
  currentName: string | null;
  cancellable: boolean;
};

type Props = {
  progress: BackupProgress | null;
  cancelling: boolean;
  onCancel: () => void;
};

const phaseLabels: Record<BackupProgress["phase"], string> = {
  checking: "バックアップの内容を確認しています",
  database: "データベースを書き出しています",
  copying: "ファイルをコピーしています",
  finalizing: "バックアップを確定しています",
  deleting: "不要なファイルを削除しています",
};

function formatDuration(seconds: number) {
  const total = Math.max(0, Math.round(seconds));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  if (hours > 0) return `${hours}時間${String(minutes).padStart(2, "0")}分`;
  return minutes > 0
    ? `${minutes}分${String(total % 60).padStart(2, "0")}秒`
    : `${total}秒`;
}

export function BackupDialog({ progress, cancelling, onCancel }: Props) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const startedAt = useRef(Date.now());
  const copyStartedAt = useRef<number | null>(null);
  const [elapsed, setElapsed] = useState(0);
  const phase = progress?.phase ?? "checking";
  if (phase === "copying") {
    copyStartedAt.current ??= Date.now();
  }

  useEffect(() => {
    // showModal により、背後の画面はクリックもフォーカスもできなくなる。
    dialogRef.current?.showModal();
    const timer = window.setInterval(
      () => setElapsed((Date.now() - startedAt.current) / 1000),
      500,
    );
    const blockKeys = (event: KeyboardEvent) => {
      event.stopPropagation();
      if (event.key === "Escape") event.preventDefault();
    };
    window.addEventListener("keydown", blockKeys, true);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("keydown", blockKeys, true);
    };
  }, []);

  const ratio = !progress
    ? 0
    : progress.totalBytes > 0
      ? progress.doneBytes / progress.totalBytes
      : progress.totalFiles > 0
        ? progress.doneFiles / progress.totalFiles
        : 0;
  const copyElapsed =
    copyStartedAt.current === null ? 0 : (Date.now() - copyStartedAt.current) / 1000;
  const remaining =
    phase === "copying" && ratio >= 0.01 && copyElapsed >= 5
      ? (copyElapsed * (1 - ratio)) / ratio
      : null;

  return (
    <dialog
      aria-label="バックアップ"
      className="m-auto w-full max-w-md rounded-2xl border border-white/[0.08] bg-[#15171d] p-6 shadow-2xl backdrop:bg-black/80"
      onCancel={(event) => event.preventDefault()}
      ref={dialogRef}
    >
      <h2 className="text-sm font-semibold text-slate-100">バックアップ</h2>
      <p className="mt-3 text-xs text-slate-200" role="status">
        {cancelling ? "中断しています…" : phaseLabels[phase]}
      </p>
      <div className="mt-3 h-2 overflow-hidden rounded-full bg-white/10">
        <div
          className="h-full rounded-full bg-violet-400 transition-[width] duration-100"
          style={{ width: `${Math.round(ratio * 100)}%` }}
        />
      </div>
      <div className="mt-2 flex justify-between gap-3 text-[11px] text-slate-400">
        <span>
          {progress && progress.totalFiles > 0
            ? `${progress.doneFiles} / ${progress.totalFiles} ファイル（${Math.round(ratio * 100)}%）`
            : ""}
        </span>
        <span>
          {progress && progress.totalBytes > 0
            ? `${formatFileSize(progress.doneBytes)} / ${formatFileSize(progress.totalBytes)}`
            : ""}
        </span>
      </div>
      <p className="mt-2 text-[11px] text-slate-400">
        経過 {formatDuration(elapsed)}
        {remaining !== null ? ` ・ 残り約 ${formatDuration(remaining)}` : ""}
      </p>
      <p className="mt-2 h-4 truncate text-[11px] text-slate-500">{progress?.currentName ?? ""}</p>
      <div className="mt-5 flex justify-end">
        <button
          className="rounded-lg border border-white/[0.08] px-4 py-2 text-xs text-slate-300 hover:bg-white/[0.05] disabled:opacity-40"
          disabled={cancelling || !(progress?.cancellable ?? true)}
          onClick={onCancel}
          type="button"
        >
          中断
        </button>
      </div>
    </dialog>
  );
}
