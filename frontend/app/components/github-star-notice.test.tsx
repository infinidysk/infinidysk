// @vitest-environment jsdom

import { cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it } from "vitest";
import { GITHUB_STAR_NOTICE_KEY, GithubStarNotice } from "./github-star-notice";

afterEach(() => {
  cleanup();
  localStorage.clear();
});

describe("GithubStarNotice", () => {
  it("asks for a star and links to the repo", async () => {
    render(<GithubStarNotice />);

    expect(await screen.findByText("Enjoying infinidysk?")).toBeTruthy();
    expect(screen.getByRole("link", { name: "Star on GitHub" }).getAttribute("href")).toBe(
      "https://github.com/infinidysk/infinidysk",
    );
  });

  it("stays hidden after it is dismissed", async () => {
    const { unmount } = render(<GithubStarNotice />);

    await userEvent.click(
      await screen.findByRole("button", { name: "Dismiss GitHub star notice" }),
    );

    expect(screen.queryByText("Enjoying infinidysk?")).toBeNull();
    expect(localStorage.getItem(GITHUB_STAR_NOTICE_KEY)).toBe("true");

    unmount();
    const { container } = render(<GithubStarNotice />);
    expect(container.innerHTML).toBe("");
  });
});
