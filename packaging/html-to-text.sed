# Plain text from the HTML copyright notices that the Rust toolchain ships (packaging/notices.sh). Tags go first, and
# &amp; last, so that an escaped entity such as &amp;lt; comes out as text, not as a character.
s/<[^>]*>//g
s/&lt;/</g
s/&gt;/>/g
s/&quot;/"/g
s/&#34;/"/g
s/&#39;/'/g
s/&#60;/</g
s/&#62;/>/g
s/&#38;/\&/g
s/&nbsp;/ /g
s/&amp;/\&/g
