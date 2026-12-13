class Maypipe < Formula
  desc "Show remote Linux Wayland apps as native macOS windows"
  homepage "https://github.com/loyalpartner/maypipe"
  url "https://github.com/loyalpartner/maypipe/releases/download/v0.1.0/maypipe-0.1.0.arm64_sonoma.bottle.tar.gz"
  sha256 "7541f841b56da992eee9ba843ad2b59c035796faea9b68df2ceea45fe14e2989"
  license all_of: ["MIT", "GPL-3.0-or-later", "MPL-2.0"]

  bottle do
    root_url "https://github.com/loyalpartner/maypipe/releases/download/v0.1.0"
    sha256 cellar: "/opt/homebrew/Cellar", arm64_sonoma: "7541f841b56da992eee9ba843ad2b59c035796faea9b68df2ceea45fe14e2989"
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
