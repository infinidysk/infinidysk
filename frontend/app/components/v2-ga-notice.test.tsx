// @vitest-environment jsdom

import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import { V2_GA_NOTICE_KEY, V2GaNotice } from "./v2-ga-notice";

afterEach(() => {
  cleanup();
  localStorage.clear();
});

describe("V2GaNotice", () => {
  it("announces the release and links to the upgrade guide", async () => {
    render(<V2GaNotice />);

    expect(await screen.findByText("infinidysk 2.0 is out")).toBeTruthy();
    expect(screen.getByRole("link", { name: "How to upgrade to 2.0" }).getAttribute("href")).toBe(
      "https://www.infinidysk.com/v2/upgrade/",
    );
  });

  it("shows again for users who dismissed the beta notice", async () => {
    localStorage.setItem("v2-beta-notice-dismissed", "true");
    render(<V2GaNotice />);

    expect(await screen.findByText("infinidysk 2.0 is out")).toBeTruthy();
  });

  it("stays hidden after it is dismissed", async () => {
    const { unmount } = render(<V2GaNotice />);

    await userEvent.click(await screen.findByRole("button", { name: "Dismiss" }));

    expect(screen.queryByText("infinidysk 2.0 is out")).toBeNull();
    expect(localStorage.getItem(V2_GA_NOTICE_KEY)).toBe("true");

    unmount();
    const { container } = render(<V2GaNotice />);
    expect(container.innerHTML).toBe("");
  });
});
