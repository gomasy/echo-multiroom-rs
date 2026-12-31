const { Namer } = require("@parcel/plugin");
const path = require("node:path");

// An installed PWA re-fetches the manifest and its icons later, so those URLs
// must survive a deploy. Everything else stays hashed, which
// src/static_files.rs serves as immutable. CommonJS because Parcel warns about
// an .mjs plugin.
module.exports = new Namer({
  name({ bundle }) {
    const asset = bundle.getMainEntry();
    // null defers to the default namer, which appends the content hash.
    if (!asset || !isInstalledIcon(asset.filePath)) {
      return null;
    }
    return path.basename(asset.filePath);
  },
});

// The SVGs beside them are sources or ordinary app assets.
function isInstalledIcon(filePath) {
  const { dir, ext } = path.parse(filePath);
  return path.basename(dir) === "icons" && ext === ".png";
}
