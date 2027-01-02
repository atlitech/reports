(() => {
  // As Unicode names them, and Noto as well.
  const scripts = ['Arabic', 'Armenian', 'Bengali', 'Devanagari', 'Ethiopic', 'Georgian', 'Gujarati', 'Gurmukhi', 'Kannada',
    'Khmer', 'Lao', 'Malayalam', 'Myanmar', 'Oriya', 'Sinhala', 'Tamil', 'Telugu', 'Thaana', 'Thai'];
  const fonts = scripts.map(script => [new RegExp(`\\p{Script=${script}}`, 'u'), `Noto Sans ${script}`]);
  const cjk = /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}\p{Script=Bopomofo}]/u;
  const any = new RegExp([cjk, ...fonts.map(([script]) => script)].map(script => script.source).join('|'), 'u');
  // The same as in fonts/05-reports-fallback.conf.
  const languages = [['HK', 'zh-HK', 'zh-MO', 'zh-Hant-HK', 'zh-Hant-MO'], ['TC', 'zh-TW', 'zh-Hant'], ['JP', 'ja'], ['KR', 'ko']];
  const cjkFont = element => 'Noto Sans CJK ' + (
    languages.find(([, ...tags]) => tags.some(tag => element.matches(`:lang(${tag})`)))?.[0] ?? 'SC');

  const roots = [document.documentElement], found = [], cjkFonts = new Set();
  for (const root of roots) {
    if (!root) continue;
    for (const element of root.querySelectorAll('*')) if (element.shadowRoot) roots.push(element.shadowRoot);
    if (!any.test(root.textContent)) continue;
    const texts = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    while (texts.nextNode()) {
      const text = texts.currentNode.data, element = texts.currentNode.parentElement;
      if (!element || !any.test(text)) continue;
      const names = fonts.filter(([script]) => script.test(text)).map(([, font]) => font), isCjk = cjk.test(text);
      if (isCjk) {
        names.push(cjkFont(element));
        cjkFonts.add(names.at(-1));
      }
      const style = getComputedStyle(element);
      found.push({ element, names, isCjk, isBold: style.fontWeight >= 600, family: style.fontFamily });
    }
  }
  // Only now, or Chromium would compute every style anew for the next look.
  const families = new Map();
  for (const { element, names, isCjk, isBold, family } of found) {
    if (!isBold && !(isCjk && cjkFonts.size > 1)) continue;
    // The first two are where Chromium looks next anyway: its standard font, and the one that has the signs.
    if (!families.has(element)) families.set(element, new Set([family, '"Times New Roman"', '"Noto Color Emoji"']));
    for (const name of names) families.get(element).add(`"${name}"`);
  }
  for (const [element, names] of families) element.style.setProperty('font-family', [...names].join(', '), 'important');
})
