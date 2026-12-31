import { UnauthorizedError } from "./api";
import { t } from "./i18n";

/** Toasts a rejected API call, except a 401 (the auth modal is open) and an abort. */
export function showApiError(showToast: (msg: string) => void, e: unknown) {
  if (e instanceof UnauthorizedError) return;
  if (e instanceof DOMException && e.name === "AbortError") return;
  showToast(`${t("common.error")}: ${e instanceof Error ? e.message : String(e)}`);
}

export async function reportErrors(
  showToast: (msg: string) => void,
  action: () => Promise<void>,
): Promise<void> {
  try {
    await action();
  } catch (e) {
    showApiError(showToast, e);
  }
}

/** reportErrors, with `setBusy` held true for the duration. */
export async function withBusy(
  setBusy: (busy: boolean) => void,
  showToast: (msg: string) => void,
  action: () => Promise<void>,
): Promise<void> {
  setBusy(true);
  try {
    await reportErrors(showToast, action);
  } finally {
    setBusy(false);
  }
}
