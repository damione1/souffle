// SPDX-License-Identifier: GPL-3.0-or-later
// Answers the release lookup of src/_data/release.js for the fixture builds.
const releases = 'https://github.com/damione1/souffle/releases/download';
globalThis.fetch = async (url) => {
  if (url !== 'https://api.github.com/repos/damione1/souffle/releases/latest') throw new Error(`Unexpected request: ${url}`);
  return Response.json({ tag_name: 'v1.2.3', draft: false, prerelease: false,
    assets: [{ name: 'Souffle.dmg', size: 1, browser_download_url: `${releases}/v1.2.3/Souffle.dmg` }] });
};
