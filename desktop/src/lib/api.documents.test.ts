// @vitest-environment jsdom
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { afterEach, expect, it, vi } from "vitest";

import { api } from "./api";

vi.mock("./tauri", () => ({ isDesktopShell: () => true }));

afterEach(clearMocks);

it("sends an existing-document attachment inside the Tauri command input", async () => {
  const ipc = vi.fn(() => ({ attachment: { id: "attachment-1" } }));
  mockIPC(ipc);

  await expect(api.attachDocument("job-1", "document-1", "resume")).resolves.toEqual({
    attachment: { id: "attachment-1" },
  });
  expect(ipc).toHaveBeenCalledWith("attach_document", {
    input: { jobId: "job-1", documentId: "document-1", kind: "resume" },
  });
});
