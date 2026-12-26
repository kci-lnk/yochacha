import { ApiError } from "@yochacha/api-client";
import { ref, watch, type Ref } from "vue";

// Slow requests may still be uploading artwork or finishing file cleanup.
// Don't infer a lock timeout (or a failed commit) from elapsed browser time.
export function useSlowWrite(busy: Ref<boolean>) {
  const slow = ref(false);
  watch(busy, (active, _, cleanup) => {
    slow.value = false;
    if (active) {
      const timer = setTimeout(() => {
        slow.value = true;
      }, 700);
      cleanup(() => clearTimeout(timer));
    }
  });
  return slow;
}

// Only a read is safe after a lost reply. Matching names, a new revision or
// an inaccessible ID describe current state, not who performed the write.
export async function checkedWrite<T>(
  write: () => Promise<T>,
  inspect: () => Promise<string | undefined>,
) {
  try {
    return await write();
  } catch (e) {
    if (
      e instanceof ApiError &&
      (e.status < 500 ||
        e.code === "write_timeout" ||
        e.code === "storage_full")
    )
      throw e;
    const hint = await inspect().catch(() => undefined);
    throw Error(hint || "操作结果待确认，请先刷新核对，避免重复提交");
  }
}
