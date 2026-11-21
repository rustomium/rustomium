/(?<year>\d{4})-(?<m>\d\d)|(?<year>x)\k<year>/u;
/[\p{Script=Greek}--[α-γ]]|[\q{abc|d}\p{RGI_Emoji}]/v;
/(?i:a)(?-s:.)(?=b)*\1[\b\cJ\0]{2,3}?/;
/[😀-😂]/u;
