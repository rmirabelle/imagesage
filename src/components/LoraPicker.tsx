import { CaretUp } from "@phosphor-icons/react";
import { useEffect, useRef, useState } from "react";
import { clampLoraStrength, loraBaseLabel, loraName, type LocalLora } from "../lib/ai";

interface ChoiceProps {
  /** The model's LoRAs, each with its starting strength. */
  library: LocalLora[];
  /** The LoRAs that the next image or clip uses, each with its strength for that job. */
  chosen: LocalLora[];
  /** The base model that each LoRA file names in its header, by file path. */
  baseModels: Record<string, string>;
  onChange: (chosen: LocalLora[]) => void;
}

const strengthIn = (chosen: LocalLora[], lora: LocalLora) => chosen.find((item) => item.file === lora.file)?.strength;

/**
 * One row for each LoRA of a model's library from Settings → Local: a check
 * mark sets whether the next image or clip uses the LoRA, and the number sets
 * how strongly. A LoRA starts at its library strength. With `showTarget`
 * (Wan 2.2), each row also says which of the two models the LoRA is for.
 */
export function LoraRows({ library, chosen, baseModels, onChange, showTarget = false, disabled = false }: ChoiceProps & { showTarget?: boolean; disabled?: boolean }) {
  /** The chosen LoRAs stay in the order of the library. */
  const choose = (file: string, strength: number | null) =>
    onChange(library.flatMap((lora) => {
      const current = lora.file === file ? strength : strengthIn(chosen, lora) ?? null;
      return current === null ? [] : [{ ...lora, strength: current }];
    }));

  return (
    <>
      {library.map((lora) => {
        const strength = strengthIn(chosen, lora);
        const name = loraName(lora.file);
        const target = showTarget ? `${lora.highNoise ? "High-noise model" : "Low-noise model"} · ` : "";
        return (
          <div key={lora.file} className="prompt-lora">
            <label title={lora.file}>
              <input type="checkbox" disabled={disabled} checked={strength !== undefined} onChange={(event) => choose(lora.file, event.target.checked ? lora.strength : null)} />
              <span className="prompt-lora-name">
                <span>{name}</span>
                <small>{target}{loraBaseLabel(baseModels[lora.file])}</small>
              </span>
            </label>
            <input
              type="number"
              min={0}
              max={2}
              step={0.05}
              aria-label={`Strength of ${name}`}
              title="1 is full strength"
              disabled={disabled || strength === undefined}
              value={strength ?? lora.strength}
              onChange={(event) => choose(lora.file, clampLoraStrength(Number(event.target.value)))}
            />
          </div>
        );
      })}
    </>
  );
}

/**
 * The prompt bar's LoRA control for a local image model: a button, and a
 * panel above it with the model's LoRA rows. The choice stays until the user
 * changes it.
 */
export function LoraPicker({
  modelName,
  library,
  chosen,
  baseModels,
  onChange,
  onManage
}: ChoiceProps & {
  modelName: string;
  /** Opens Settings → Local, where the library is. */
  onManage: () => void;
}) {
  const [open, setOpen] = useState(false);
  /** Where the panel goes: above the button, with their right edges in line. */
  const [place, setPlace] = useState({ right: 0, bottom: 0 });
  const root = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (!open) return;
    const onMouseDown = (event: MouseEvent) => {
      if (!root.current?.contains(event.target as Node)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        setOpen(false);
        button.current?.focus();
      }
    };
    const close = () => setOpen(false);
    document.addEventListener("mousedown", onMouseDown);
    document.addEventListener("keydown", onKeyDown);
    window.addEventListener("resize", close);
    window.addEventListener("blur", close);
    return () => {
      document.removeEventListener("mousedown", onMouseDown);
      document.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("resize", close);
      window.removeEventListener("blur", close);
    };
  }, [open]);

  const toggleOpen = () => {
    const rect = button.current?.getBoundingClientRect();
    if (rect) setPlace({ right: Math.max(8, window.innerWidth - rect.right), bottom: window.innerHeight - rect.top + 6 });
    setOpen((current) => !current);
  };

  const used = library.filter((lora) => strengthIn(chosen, lora) !== undefined);
  const summary = used.length
    ? `The next image uses ${used.map((lora) => `${loraName(lora.file)} at ${strengthIn(chosen, lora)}`).join(", ")}.`
    : "The next image uses no LoRA.";

  return (
    <div className="prompt-loras" ref={root}>
      <button
        ref={button}
        type="button"
        className={`prompt-loras-button${used.length ? " active" : ""}`}
        aria-haspopup="dialog"
        aria-expanded={open}
        data-help={`Choose which LoRAs of ${modelName} the next image uses, and how strongly. ${summary}`}
        onClick={toggleOpen}
      >
        <span>LoRAs · {used.length || "none"}</span>
        <CaretUp size={11} weight="bold" />
      </button>
      {open && (
        <div className="prompt-loras-panel" role="dialog" aria-label={`LoRAs of ${modelName}`} style={{ right: place.right, bottom: place.bottom }}>
          {library.length === 0 && <p>{modelName} has no LoRAs yet. Add them in Settings.</p>}
          <LoraRows library={library} chosen={chosen} baseModels={baseModels} onChange={onChange} />
          <button
            type="button"
            className="settings-link"
            onClick={() => {
              setOpen(false);
              onManage();
            }}
          >
            {library.length ? "Add or remove LoRAs in Settings…" : "Open Settings…"}
          </button>
        </div>
      )}
    </div>
  );
}
