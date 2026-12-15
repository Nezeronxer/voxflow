const glyphs = {
  dashboard: <>
    <path d="M4 14Q4 12 6 10L14 3.7Q16 2 18 3.7L26 10Q28 12 28 14V25Q28 29 24 29H20V21A4 4 0 0 0 12 21V29H8Q4 29 4 25Z" />
    <path d="M2 14 14 4Q16 2 18 4L30 14" fill="none" strokeWidth="2.5" />
  </>,
  asr: <>
    <rect x="9" y="2" width="14" height="19" rx="7" />
    <path d="M4 14a12 12 0 0 0 24 0M16 26v4m-5 0h10" strokeWidth="2" fill="none"/>
    <path d="M10 9h4m-4 4h6m-6 4h4" stroke="#253c5b" strokeWidth="1.5"/>
  </>,
  text: <>
    <path d="M4 17Q14 15 15.5 5Q17 15 27 17Q17 19 15.5 29Q14 19 4 17Z" />
    <path d="M20 6.5Q25 6 25.5 1Q26 6 31 6.5Q26 7 25.5 12Q25 7 20 6.5ZM2 25Q5 24 6 21Q7 24 10 25Q7 26 6 29Q5 26 2 25Z" fill="#bbebff" />
  </>,
  history: <>
    <circle cx="16" cy="16" r="12.5"/>
    <circle cx="16" cy="16" r="10.3" fill="#12253b88" stroke="none"/>
    <path d="M16 9v7l5 3" fill="none" stroke="#e0faff" strokeWidth="2"/>
    <path d="m1.5 5.5 8 3-7 5Z" fill="#bceaff"/>
  </>,
  dictionary: <>
    <path d="M3 5Q10 3 16 7Q22 3 29 5V26Q22 24 16 28Q10 24 3 26Z"/>
    <path d="M16 7v20M7 11l5 1m-5 4 5 1m-5 4 4 .8" fill="none" stroke="#203955" strokeWidth="1.4"/>
    <path d="M20 5q2-1 5-1v14l-2.5-2-2.5 2Z" fill="#81dcfc"/>
  </>,
  settings: <>
    <path fillRule="evenodd" d="M13 2H19L20 5.5L23 7L26.5 6L30 12L27.4 14.5V17.5L30 20L26.5 26L23 25L20 26.5L19 30H13L12 26.5L9 25L5.5 26L2 20L4.6 17.5V14.5L2 12L5.5 6L9 7L12 5.5ZM16 10A6 6 0 1 0 16 22A6 6 0 1 0 16 10Z"/>
  </>,
};

export default function SectionIcon({name}: {name: keyof typeof glyphs}) {
  return <svg aria-hidden="true" className="section-icon" viewBox="0 0 32 32"
    fill={`url(#glass-${name})`} stroke={`url(#rim-${name})`} strokeWidth="1.25"
    strokeLinecap="round" strokeLinejoin="round">
    <defs>
      <linearGradient id={`glass-${name}`} x1=".2" y1="0" x2=".7" y2="1">
        <stop stopColor="#fff" stopOpacity=".95"/>
        <stop offset=".4" stopColor="#bad5f5" stopOpacity=".63"/>
        <stop offset=".43" stopColor="#b0c4df" stopOpacity=".39"/>
        <stop offset=".76" stopColor="#708eb9" stopOpacity=".44"/>
        <stop offset="1" stopColor="#77dfff" stopOpacity=".8"/>
      </linearGradient>
      <linearGradient id={`rim-${name}`} x1=".1" y1="0" x2=".75" y2="1">
        <stop stopColor="white"/><stop offset=".52" stopColor="#e2edff" stopOpacity=".6"/>
        <stop offset="1" stopColor="#75e1ff"/>
      </linearGradient>
    </defs>
    {glyphs[name]}
  </svg>;
}
