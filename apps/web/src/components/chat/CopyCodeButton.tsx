import { CheckIcon, CopyIcon } from "lucide-react";
import { useEffect, useState } from "react";
import { useT } from "~/i18n";
import { copyText } from "~/lib/utils";
import { toast } from "~/state/toast";
import { Tip } from "../ui/overlay";

export function CopyCodeButton({ code }: { code: string }) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1200);
    return () => clearTimeout(timer);
  }, [copied]);

  const copy = async () => {
    const ok = await copyText(code).catch(() => false);
    setCopied(ok);
    if (!ok) toast.error(t("code.copyFailed"));
  };
  const label = t(copied ? "common.copied" : "common.copy");
  return (
    <Tip label={label}>
      <button
        type="button"
        aria-label={label}
        onClick={() => void copy()}
        className="inline-flex size-6 cursor-pointer items-center justify-center rounded-md opacity-70 hover:bg-accent hover:opacity-100"
      >
        {copied ? <CheckIcon className="size-3.5" /> : <CopyIcon className="size-3.5" />}
      </button>
    </Tip>
  );
}
