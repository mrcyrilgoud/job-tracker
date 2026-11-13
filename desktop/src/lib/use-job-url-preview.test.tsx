// @vitest-environment jsdom
import { act, createElement, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { JobUrlPreview } from "@/lib/api";

const apiMocks = vi.hoisted(() => ({ previewJobUrl: vi.fn() }));

vi.mock("@/lib/api", () => ({ api: apiMocks }));

import { useJobUrlPreview } from "./use-job-url-preview";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const FIRST_URL = "https://example.com/jobs/first";
const SECOND_URL = "https://example.com/jobs/second";

function preview(title: string, companyName: string): JobUrlPreview {
  return { title, companyName, description: null, board: null, careersUrl: null };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((resolvePromise, rejectPromise) => {
    resolve = resolvePromise;
    reject = rejectPromise;
  });
  return { promise, resolve, reject };
}

function Harness() {
  const [url, setUrl] = useState(FIRST_URL);
  const [title, setTitle] = useState("");
  const [companyName, setCompanyName] = useState("");
  const discovery = useJobUrlPreview({ url, title, companyName, setTitle, setCompanyName });

  return createElement(
    "div",
    null,
    createElement("button", {
      type: "button",
      "data-testid": "change-url",
      onClick: () => {
        setUrl(SECOND_URL);
        discovery.clearDiscoveryForUrlChange();
      },
    }, "Change URL"),
    createElement("button", {
      type: "button",
      "data-testid": "find-details",
      disabled: discovery.isAutofilling,
      onClick: () => void discovery.onAutofill(),
    }, discovery.isAutofilling ? "Finding details…" : "Find details"),
    createElement("output", { "data-testid": "title" }, title),
    createElement("output", { "data-testid": "company" }, companyName),
    createElement("output", { "data-testid": "preview" }, discovery.preview?.title ?? ""),
    discovery.autofillError
      ? createElement("p", { role: "alert" }, discovery.autofillError)
      : null,
  );
}

describe("useJobUrlPreview URL changes", () => {
  let host: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    apiMocks.previewJobUrl.mockReset();
    host = document.createElement("div");
    document.body.append(host);
    root = createRoot(host);
    act(() => root.render(createElement(Harness)));
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    host.remove();
  });

  it("re-enables preview immediately and ignores a stale success", async () => {
    const first = deferred<JobUrlPreview>();
    const second = deferred<JobUrlPreview>();
    apiMocks.previewJobUrl.mockImplementation((url: string) =>
      url === FIRST_URL ? first.promise : second.promise,
    );

    await act(async () => host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.click());
    expect(host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.disabled).toBe(true);

    act(() => host.querySelector<HTMLButtonElement>("[data-testid='change-url']")!.click());
    expect(host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.disabled).toBe(false);

    await act(async () => host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.click());
    expect(apiMocks.previewJobUrl).toHaveBeenNthCalledWith(2, SECOND_URL);

    await act(async () => {
      first.resolve(preview("Stale title", "Stale company"));
      await first.promise;
    });
    expect(host.querySelector("[data-testid='title']")!.textContent).toBe("");
    expect(host.querySelector("[data-testid='preview']")!.textContent).toBe("");

    await act(async () => {
      second.resolve(preview("Current title", "Current company"));
      await second.promise;
    });
    expect(host.querySelector("[data-testid='title']")!.textContent).toBe("Current title");
    expect(host.querySelector("[data-testid='company']")!.textContent).toBe("Current company");
  });

  it("ignores a stale failure after the URL changes", async () => {
    const first = deferred<JobUrlPreview>();
    apiMocks.previewJobUrl.mockReturnValueOnce(first.promise).mockResolvedValueOnce(
      preview("Current title", "Current company"),
    );

    await act(async () => host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.click());
    act(() => host.querySelector<HTMLButtonElement>("[data-testid='change-url']")!.click());
    expect(host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.disabled).toBe(false);

    await act(async () => {
      first.reject(new Error("stale preview failure"));
      await first.promise.catch(() => undefined);
    });
    expect(host.querySelector("[role='alert']")).toBeNull();

    await act(async () => host.querySelector<HTMLButtonElement>("[data-testid='find-details']")!.click());
    expect(host.querySelector("[data-testid='title']")!.textContent).toBe("Current title");
  });
});
