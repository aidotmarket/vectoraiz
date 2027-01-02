import { useEffect, useRef, useState } from "react";
import { invoke, type PublishDraft } from "../lib/native";
import type { View } from "../lib/desktop";

export function usePublishing(view: View, indexedFolder?: string | null) {
  const [publishDraft, setPublishDraft] = useState<PublishDraft>();
  const previousFolder = useRef(indexedFolder);
  useEffect(() => {
    if (previousFolder.current && previousFolder.current !== indexedFolder) {
      setPublishDraft(undefined);
    }
    previousFolder.current = indexedFolder;
  }, [indexedFolder]);
  const [draftFolder, setDraftFolder] = useState<string>();
  const [listingReason, setListingReason] = useState(
    "Listing availability could not be checked. Try reopening Settings.",
  );
  const [listingTestSwitch, setListingTestSwitch] = useState(false);
  const [listingPreview, setListingPreview] = useState(false);
  const [showListingReview, setShowListingReview] = useState(false);
  const [estatePreview, setEstatePreview] = useState(false);
  const [showEstateInventory, setShowEstateInventory] = useState(false);
  useEffect(() => {
    let active = true;
    const refresh = () => {
      void invoke<{
        reason: string;
        listing_authority_preview_v1?: boolean;
        estate_broker_preview_v1?: boolean;
        test_switch_on?: boolean;
        code?: string;
      }>("listing_status")
        .then((status) => {
          if (active) setListingTestSwitch(status?.test_switch_on === true);
          if (active)
            setListingPreview(
              status?.listing_authority_preview_v1 === true && status.code === "REVIEW_REQUIRED",
            );
          if (active)
            setEstatePreview(
              status?.estate_broker_preview_v1 === true &&
                status.listing_authority_preview_v1 === true &&
                status.code === "REVIEW_REQUIRED",
            );
          if (active)
            setListingReason(typeof status?.reason === "string" ? status.reason : "Listing is unavailable.");
        })
        .catch(() => {
          if (active) {
            setListingPreview(false);
            setEstatePreview(false);
            setListingReason("Listing availability could not be checked. Try reopening Settings.");
          }
        });
    };
    refresh();
    const timer = window.setInterval(refresh, 5000);
    window.addEventListener("focus", refresh);
    return () => {
      active = false;
      window.clearInterval(timer);
      window.removeEventListener("focus", refresh);
    };
  }, [view]);
  return {
    publishDraft,
    setPublishDraft,
    draftFolder,
    setDraftFolder,
    listingReason,
    listingTestSwitch,
    listingPreview,
    showListingReview,
    setShowListingReview,
    estatePreview,
    showEstateInventory,
    setShowEstateInventory,
  };
}
