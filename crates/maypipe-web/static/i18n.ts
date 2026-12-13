// Text on the page follows the browser's language: Chinese if it is the preferred one, otherwise
// English.
const chinese = /^zh\b/.test(navigator.language);

export const tr = (english: string, chineseText: string) => (chinese ? chineseText : english);
