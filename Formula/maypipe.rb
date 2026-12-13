class Maypipe < Formula
  desc "Show remote Linux Wayland apps as native macOS windows"
  homepage "https://github.com/loyalpartner/maypipe"
  url "https://github.com/loyalpartner/maypipe/releases/download/v0.2.2/maypipe-0.2.2.arm64_sonoma.bottle.tar.gz"
  sha256 "a2d905a836b8cbeec44dc81adbd2658001a9c3ae8d3eaa77cd35abfad0060cad"
  license all_of: ["MIT", "GPL-3.0-or-later", "MPL-2.0"]

  bottle do
    root_url "https://github.com/loyalpartner/maypipe/releases/download/v0.2.2"
    sha256 cellar: "/opt/homebrew/Cellar", arm64_sonoma: "a2d905a836b8cbeec44dc81adbd2658001a9c3ae8d3eaa77cd35abfad0060cad"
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
