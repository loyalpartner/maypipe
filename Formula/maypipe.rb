class Maypipe < Formula
  desc "Show remote Linux Wayland apps as native macOS windows"
  homepage "https://github.com/loyalpartner/maypipe"
  url "https://github.com/loyalpartner/maypipe/releases/download/v0.2.1/maypipe-0.2.1.arm64_sonoma.bottle.tar.gz"
  sha256 "a958f5fff326f243a6f4b53b5ed311231bf5c22837fee6977c42d32d2cfe65b0"
  license all_of: ["MIT", "GPL-3.0-or-later", "MPL-2.0"]

  bottle do
    root_url "https://github.com/loyalpartner/maypipe/releases/download/v0.2.1"
    sha256 cellar: "/opt/homebrew/Cellar", arm64_sonoma: "a958f5fff326f243a6f4b53b5ed311231bf5c22837fee6977c42d32d2cfe65b0"
  end

  depends_on arch: :arm64
  depends_on "libxkbcommon"
  depends_on "lz4"
  depends_on macos: :sonoma
  depends_on "zstd"

  def install
    prefix.install Dir["#{version}/*"]
  end

  def caveats
    <<~EOS
      Show a program from a remote Linux machine:
        maypipe ssh user@host PROGRAM
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/maypipe --version")
    assert_match "waypipe", shell_output("#{libexec}/waypipe --version")
  end
end
