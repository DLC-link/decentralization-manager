import { TextField, type TextFieldProps } from "@mui/material";
import { fieldHelpAdornment } from "../../FieldHelp";

type HelpTextFieldProps = Omit<TextFieldProps, "slotProps"> & {
  /** Every slot but `input`, which holds the help icon. */
  slotProps?: Omit<NonNullable<TextFieldProps["slotProps"]>, "input"> & {
    input?: never;
  };
  label: string;
  /** The text of the help icon's tooltip. */
  help: string;
  /**
   * The field name in the help icon's aria label, "Help for <name>".
   * Defaults to `label`.
   */
  helpLabel?: string;
};

/**
 * A TextField with a help icon at its end. The icon takes `slotProps.input`,
 * so the props accept every other slot only.
 */
export const HelpTextField = ({
  help,
  helpLabel,
  slotProps,
  ...props
}: HelpTextFieldProps) => (
  <TextField
    {...props}
    slotProps={{
      ...slotProps,
      input: {
        endAdornment: fieldHelpAdornment(
          help,
          `Help for ${helpLabel ?? props.label}`,
        ),
      },
    }}
  />
);
