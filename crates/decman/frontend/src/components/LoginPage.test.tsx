// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { TAGLINES } from "../loginTagline";
import { LoginPage } from "./LoginPage";

beforeEach(() => localStorage.clear());
afterEach(cleanup);

describe("LoginPage tagline", () => {
  it("shows the next line after each login and loops", () => {
    const onLogin = vi.fn();
    for (const line of [...TAGLINES, TAGLINES[0]]) {
      render(<LoginPage onLogin={onLogin} />);
      expect(screen.getByText(line)).toBeTruthy();
      fireEvent.click(screen.getByRole("button", { name: "Log in" }));
      cleanup();
    }
    expect(onLogin).toHaveBeenCalledTimes(TAGLINES.length + 1);
  });

  it("keeps its line when the page reloads without a login", () => {
    render(<LoginPage onLogin={() => {}} />);
    cleanup();
    render(<LoginPage onLogin={() => {}} />);
    expect(screen.getByText(TAGLINES[0])).toBeTruthy();
  });

  it("falls back to the first line when the stored value is invalid", () => {
    localStorage.setItem("login-tagline", "not a number");
    render(<LoginPage onLogin={() => {}} />);
    expect(screen.getByText(TAGLINES[0])).toBeTruthy();
  });
});
