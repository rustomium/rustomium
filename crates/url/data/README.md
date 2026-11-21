# Public Suffix List

`public_suffix_list.dat` is the unmodified Public Suffix List from
<https://publicsuffix.org/list/public_suffix_list.dat> (version and commit
in its header). It is embedded by `src/psl.rs`.

The list is data licensed under the Mozilla Public License 2.0
(<https://mozilla.org/MPL/2.0/>); see the header of the file. It is
shipped as a separate, unmodified file. Update it by replacing the file
with a fresh download and running `cargo test -p rustomium-url`.
