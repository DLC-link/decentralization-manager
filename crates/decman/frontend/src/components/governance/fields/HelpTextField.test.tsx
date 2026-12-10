import { render, screen } from "@testing-library/react";
import type { ComponentProps } from "react";
import { describe, expect, it } from "vitest";

import { HelpTextField } from "./HelpTextField";

describe("HelpTextField", () => {
  it("names the help icon after the label", () => {
    render(<HelpTextField label="Provider Party" value="" help="Who provides it." />);

    expect(screen.getByRole("textbox", { name: /^Provider Party/ })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Help for Provider Party" })).toBeTruthy();
  });

  it("uses helpLabel in the icon name when given", () => {
    render(
      <HelpTextField
        label="Timeout (microseconds)"
        helpLabel="Timeout"
        value=""
        help="How long it lasts."
      />,
    );

    expect(screen.getByRole("button", { name: "Help for Timeout" })).toBeTruthy();
  });

  it("keeps the other slot props", () => {
    render(
      <HelpTextField
        label="Amount"
        type="number"
        value=""
        help="How much."
        slotProps={{ htmlInput: { min: 0, step: "any" } }}
      />,
    );

    const input = screen.getByRole("spinbutton", { name: /^Amount/ });
    expect(input.getAttribute("min")).toBe("0");
    expect(input.getAttribute("step")).toBe("any");
    expect(screen.getByRole("button", { name: "Help for Amount" })).toBeTruthy();
  });

  it("does not accept an input slot, which holds the help icon", () => {
    // tsc -b checks this file, so the build fails if the props type ever
    // accepts slotProps.input again, written inline or kept in a variable.
    const inline: ComponentProps<typeof HelpTextField> = {
      label: "Amount",
      help: "How much.",
      // @ts-expect-error The help icon owns slotProps.input.
      slotProps: { input: { readOnly: true } },
    };
    const slots = { input: { readOnly: true }, htmlInput: { min: 0 } };
    const kept: ComponentProps<typeof HelpTextField> = {
      label: "Amount",
      help: "How much.",
      // @ts-expect-error The help icon owns slotProps.input.
      slotProps: slots,
    };

    expect([inline.label, kept.label]).toEqual(["Amount", "Amount"]);
  });
});
