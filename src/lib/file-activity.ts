import type { FileChangeEvent, FileUploadStatus } from "@/types";

// The backend keeps the same number of each (MAX_FILE_CHANGE_LOG and
// MAX_UPLOAD_STATUS_LOG in src-tauri/src/activity.rs) and never sends more in
// one event.
export const MAX_FILE_CHANGES = 500;
export const MAX_UPLOAD_STATUSES = 1000;

export type UploadStatuses = Map<string, FileUploadStatus["status"]>;

/**
 * The list of file changes after a `file_changes` event. The event carries
 * the changes since the last one, oldest first and one per path; the list is
 * newest first, one row per path. Applied once per event, so a folder
 * reporting thousands of changes a second redraws the list about ten times a
 * second rather than once per file.
 */
export function withFileChanges(
  shown: FileChangeEvent[],
  changes: FileChangeEvent[],
  limit: number = MAX_FILE_CHANGES
): FileChangeEvent[] {
  if (changes.length === 0) return shown;
  // The latest change per path, in the order they happened
  const latest = new Map<string, FileChangeEvent>();
  for (const change of changes) {
    latest.delete(change.path);
    latest.set(change.path, change);
  }
  const next = [...latest.values()].reverse().slice(0, limit);
  for (const change of shown) {
    if (next.length >= limit) break;
    if (!latest.has(change.path)) next.push(change);
  }
  return next;
}

/**
 * The list of file changes after loading the backend's backlog (newest
 * first), which holds what was reported before this window was listening.
 * Anything already shown arrived live and is newer, so it wins.
 */
export function withFileChangeBacklog(
  shown: FileChangeEvent[],
  backlog: FileChangeEvent[],
  limit: number = MAX_FILE_CHANGES
): FileChangeEvent[] {
  if (backlog.length === 0) return shown;
  const seen = new Set(shown.map((change) => change.path));
  return [...shown, ...backlog.filter((change) => !seen.has(change.path))].slice(
    0,
    limit
  );
}

// Past the limit, the status that changed longest ago makes room. A status
// that changes again goes to the back, as it does in the backend's own log:
// the backend sends only the latest status per file, and this way the window
// ends up holding the same as if it had been sent every one.
function hold(
  statuses: UploadStatuses,
  path: string,
  status: FileUploadStatus["status"],
  limit: number
) {
  statuses.delete(path);
  statuses.set(path, status);
  if (statuses.size > limit) {
    const oldest = statuses.keys().next().value;
    if (oldest !== undefined) statuses.delete(oldest);
  }
}

/** The upload status per path after a `file_upload_statuses` event. */
export function withUploadStatuses(
  held: UploadStatuses,
  statuses: FileUploadStatus[],
  limit: number = MAX_UPLOAD_STATUSES
): UploadStatuses {
  if (statuses.length === 0) return held;
  const next = new Map(held);
  for (const status of statuses) {
    hold(next, status.relative_path, status.status, limit);
  }
  return next;
}

/**
 * The upload status per path after loading the backend's backlog. A status
 * already held arrived live and is newer, so it wins.
 */
export function withUploadStatusBacklog(
  held: UploadStatuses,
  backlog: FileUploadStatus[],
  limit: number = MAX_UPLOAD_STATUSES
): UploadStatuses {
  if (backlog.length === 0) return held;
  const next: UploadStatuses = new Map();
  for (const status of backlog) {
    hold(next, status.relative_path, status.status, limit);
  }
  for (const [path, status] of held) hold(next, path, status, limit);
  return next;
}
