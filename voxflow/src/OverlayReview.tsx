import { useState } from "react";
import Overlay from "./Overlay";

const modes = [
  ["idle", "Ожидание"], ["recording", "Запись"], ["stream", "Проверка текста"],
  ["long", "Длинная фраза"], ["processing", "Обработка"], ["retry", "Повтор"], ["final", "Итог"], ["error", "Ошибка"],
];

export default function OverlayReview() {
  const [mode, setMode] = useState("stream");
  const [dark, setDark] = useState(false);
  return (
    <main className="review" style={{background: dark ? "#121c2d" : "#e3ebf5"}}>
      <style>{`
        .review { min-height:100vh; padding:32px; }
        .review nav { display:flex; justify-content:center; gap:8px; flex-wrap:wrap; position:relative; z-index:1; }
        .review .aq-root { align-items:center; cursor:default; }
        .review .aq-pill, .review .aq-pill * { cursor:default; pointer-events:auto; }
        .review button[aria-pressed=true] { background:#135879; color:white; }
      `}</style>
      <nav aria-label="Вид плашки">
        {modes.map(([key, title]) => <button className="btn btn-sm" type="button" key={key}
          aria-pressed={key === mode} onClick={() => setMode(key)}>{title}</button>)}
        <button className="btn btn-sm" type="button" onClick={() => setDark(!dark)}>{dark ? "Светлый фон" : "Тёмный фон"}</button>
      </nav>
      <Overlay key={mode} previewScene={mode} />
    </main>
  );
}
