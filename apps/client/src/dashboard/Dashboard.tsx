// The built-in dashboard (design §2.10): the client's home view
// (../home/Overview.tsx), rendered on `stitch.live`, under its own header.
import { Overview } from "../home/Overview";
import { useClock } from "../home/Home";
import { live, problem } from "./source";

const Logo = () => (
  <svg class="logo" viewBox="0 0 1024 1024" aria-hidden="true"><defs>
    <linearGradient id="ib" x1="160" y1="0" x2="864" y2="1024" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#252B3D" /><stop offset="1" stop-color="#131A29" /></linearGradient>
    <linearGradient id="iw" x1="420" y1="218" x2="604" y2="806" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#FFC092" /><stop offset=".48" stop-color="#FF927A" /><stop offset="1" stop-color="#EF706D" /></linearGradient>
    <linearGradient id="ic" x1="330" y1="626" x2="694" y2="398" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#61C5C5" /><stop offset="1" stop-color="#BAF1DC" /></linearGradient>
    <mask id="ix" maskUnits="userSpaceOnUse" x="0" y="0" width="1024" height="1024"><rect width="1024" height="1024" fill="white" /><path d="M326 626 C410 626 446 562 512 512 C578 462 614 398 698 398" fill="none" stroke="black" stroke-width="140" stroke-linecap="round" /></mask></defs>
    <rect width="1024" height="1024" fill="url(#ib)" />
    <path d="M704 286 C624 210 400 214 338 316 C270 428 380 486 512 512 C644 538 754 596 686 708 C624 810 400 814 320 738" fill="none" stroke="url(#iw)" stroke-width="108" stroke-linecap="round" mask="url(#ix)" />
    <path d="M326 626 C410 626 446 562 512 512 C578 462 614 398 698 398" fill="none" stroke="url(#ic)" stroke-width="104" stroke-linecap="round" />
  </svg>
);

export function Dashboard() {
  useClock();
  const p = problem.value;
  const lv = live.value;
  return (
    <div class="dash">
      <header class="dtop">
        <Logo />
        <h1><span>Stitch</span> dashboard</h1>
        <span class={"live" + (lv.ok ? "" : " off")}><i />{lv.ok ? `live · ${lv.at!.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}` : lv.at ? "not live" : "connecting…"}</span>
      </header>
      {p && <div class="panel ask problem">{p.consent && <b>This dashboard needs your permission</b>}<div>{p.text}</div></div>}
      {!p?.consent && <Overview />}
    </div>
  );
}
