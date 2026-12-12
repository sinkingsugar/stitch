import { useState } from "preact/hooks";
import * as S from "./store";

/** Decline, with an optional reason given to the model (as the TUI and the
 * phone take one). Enter in the field declines. Key it by the question's id so
 * a new question starts with an empty field. */
export function Decline({ id, label }: { id: string; label?: string }) {
  const [why, setWhy] = useState("");
  const decline = () => void S.answer(id, false, false, why.trim() || null);
  return (
    <>
      <input
        class="why"
        placeholder="Why not (optional)"
        aria-label={label ?? "Why not"}
        value={why}
        onInput={(e) => setWhy(e.currentTarget.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.isComposing) {
            e.preventDefault();
            decline();
          }
        }}
      />
      <button class="danger" onClick={decline}>Decline</button>
    </>
  );
}
