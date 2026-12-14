import {fireEvent, render, screen} from "@testing-library/react";
import {expect, it, vi} from "vitest";
import {invoke} from "@tauri-apps/api/core";
import {EstateAuthority} from "./EstateAuthority";

vi.mock("@tauri-apps/api/core", () => ({invoke: vi.fn()}));

it("requires an attested scope and submits private provenance with date-only inputs", async () => {
  const scope = "opaque-scope-ref";
  vi.mocked(invoke).mockResolvedValue({
    scope_ref: scope, source_count: 1, item_count: 1, child_count: 1, document_sha256: "a".repeat(64),
  });
  const onReview = vi.fn();
  const onError = vi.fn();
  const props = {generation: "generation", itemIds: [7], sourceLabels: ["example.txt"], disabled: false, onReview, onError};
  const {rerender} = render(<EstateAuthority {...props} />);
  const fields = {
    "Local estate ID": "private-id", "Estate name": "Private Estate", "Seller name": "Seller",
    "Public authority statement": "Reviewed mandate.", "Valid from (UTC)": "2024-02-29",
    "Last valid day (UTC)": "2024-03-01", "Local mandate document path": "/private/document",
  };
  Object.entries(fields).forEach(([label, value]) => {
    fireEvent.change(screen.getByLabelText(new RegExp(label.replace(/[()]/g, "."))), {target: {value}});
  });
  const button = () => screen.getByRole("button", {name: "Confirm mandate and prepare exact preview"});
  fireEvent.click(screen.getByRole("button", {name: "Review scope and document hash"}));
  await screen.findByText("a".repeat(64));
  expect(invoke).toHaveBeenCalledWith("estate_authority_scope", {
    generation: "generation", itemIds: [7], documentRef: "/private/document",
  });
  expect(button()).toBeDisabled();
  fireEvent.change(screen.getByLabelText("Date received (UTC)", {exact: true}), {target: {value: "2024-02-28"}});
  fireEvent.change(screen.getByLabelText("Custody action, transformation or exclusion"),
    {target: {value: "received and inventoried"}});
  fireEvent.click(screen.getByRole("checkbox"));
  fireEvent.click(button());
  expect(onReview).toHaveBeenCalledWith(expect.objectContaining({
    estate_id: "private-id", scope, valid_from: "2024-02-29",
    last_valid_day: "2024-03-01", scope_and_basis_attested: true,
  }), [expect.objectContaining({source: 0, received_on: "2024-02-28", actor: "Seller"})]);
  rerender(<EstateAuthority {...props} itemIds={[8]} />);
  expect(screen.queryByRole("checkbox")).toBeNull();
  expect(onError).not.toHaveBeenCalled();
});
