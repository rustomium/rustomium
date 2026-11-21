'aBc-dEf'.replace(/(?<w>[a-z]+)/gi, '[$<w>]').split('-').map(s => s.padStart(8, '*')).join('|');
/(a+)+b/.test('aaaaaaaaaaaaaaaaaaaaac');
