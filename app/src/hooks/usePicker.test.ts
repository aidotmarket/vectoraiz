import { act, renderHook } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { pickPaths } from "../lib/native";
import { usePicker } from "./usePicker";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn().mockResolvedValue(null) }));

it("treats native folder cancellation as an empty selection without manual fallback", async () => {
  expect(await pickPaths("folder")).toEqual([]);
  expect(await pickPaths("output")).toEqual([]);
  expect(invoke).toHaveBeenLastCalledWith("pii_pick_output_folder");
  const choose = vi.fn();
  const { result } = renderHook(() => usePicker(choose, false, false));
  await act(() => result.current.choose("folder"));
  expect(result.current.message).toBe("");
  expect(result.current.fallback).toBe(false);
  expect(result.current.manual).toBe(false);
  expect(choose).not.toHaveBeenCalled();
});
