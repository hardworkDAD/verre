import { type CxOptions, cx } from "class-variance-authority";
import { extendTailwindMerge } from "tailwind-merge";

const twMerge = extendTailwindMerge({
  extend: { theme: { text: ["2xs", "3xs"] } },
});

export function cn(...inputs: CxOptions) {
  return twMerge(cx(inputs));
}

/** `crypto.randomUUID` needs a secure context, which a LAN page over plain HTTP is not. */
export function randomId() {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

export const isMac = /mac|iphone|ipad/i.test(navigator.platform);

export async function copyText(text: string) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const area = document.createElement("textarea");
    area.value = text;
    area.setAttribute("readonly", "");
    area.style.position = "fixed";
    area.style.opacity = "0";
    area.style.pointerEvents = "none";
    const host = document.activeElement?.closest('[role="menu"], [role="dialog"], [role="alertdialog"]') ?? document.body;
    host.append(area);
    try {
      area.focus({ preventScroll: true });
      area.select();
      area.setSelectionRange(0, text.length);
      return document.activeElement === area && document.execCommand("copy");
    } finally {
      area.remove();
    }
  }
}

export function overlayOpen() {
  return document.querySelector('[role="dialog"], [role="alertdialog"], [role="menu"], [role="listbox"]') !== null;
}
