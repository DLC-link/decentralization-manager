const STORAGE_KEY = "login-tagline";

export const TAGLINES = [
  "Many hands. One party.",
  "Power, shared.",
  "Agree first. Then act.",
  "It takes a quorum.",
  "Control is a team sport.",
  "Strength in signers.",
  "Signed, together.",
  "Rule together.",
];

const storedIndex = () => {
  try {
    const index = Number(localStorage.getItem(STORAGE_KEY));
    return Number.isInteger(index) && index >= 0 ? index % TAGLINES.length : 0;
  } catch {
    return 0;
  }
};

export const currentTagline = () => TAGLINES[storedIndex()];

/** Called on login, so a reload of the login page keeps its line. */
export const advanceTagline = () => {
  try {
    localStorage.setItem(STORAGE_KEY, String((storedIndex() + 1) % TAGLINES.length));
  } catch {
    // Without storage the page shows the first line every time.
  }
};
