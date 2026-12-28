project('gity', 'rust',
  version: '2026.8',
  license: 'GPL-3.0-or-later',
  meson_version: '>= 1.0.0',
)

# Import modules
gnome = import('gnome')
i18n = import('i18n')
fs = import('fs')

# Dependencies (for pkg-config checks, actual Rust deps come from Cargo.toml)
dependency('gtk4', version: '>= 4.18')
dependency('libadwaita-1', version: '>= 1.8')
dependency('glib-2.0')
dependency('gio-2.0')
# Linked by glycin, which decodes image diff previews in a sandbox
dependency('libseccomp')
dependency('fontconfig')

# Find cargo
cargo = find_program('cargo', required: true)

# Determine build profile based on buildtype
build_profile = get_option('buildtype') == 'debug' ? 'debug' : 'release'
cargo_build_dir = meson.current_build_dir() / 'target' / build_profile
gity_binary = cargo_build_dir / 'gity'

# GSettings schema directory setup
schema_dir = meson.current_build_dir() / 'schemas'

# Compile schemas in build directory for development
# gnome.compile_schemas compiles to builddir by default
schema_compile = gnome.compile_schemas(
  build_by_default: true,
  depend_files: files('data/com.markdeepwell.GitY.gschema.xml'),
)

# The compiled schema will be in the build directory as gschemas.compiled
# For consistency, we'll reference the build directory for schemas

# Schema installation
install_data(
  'data/com.markdeepwell.GitY.gschema.xml',
  install_dir: get_option('datadir') / 'glib-2.0' / 'schemas',
)

# Translations merged into the desktop file and metainfo. i18n.merge_file does
# not rebuild its output when a translation changes, so run msgfmt directly and
# depend on every .po file. Reading LINGUAS also makes Meson reconfigure when a
# language is added; otherwise an existing build directory would not install it.
msgfmt = find_program('msgfmt')
po_dir = meson.current_source_dir() / 'po'
po_files = files('po/LINGUAS')
foreach line : fs.read('po/LINGUAS').split('\n')
  if not line.strip().startswith('#')
    foreach language : line.split()
      po_files += files('po' / language + '.po')
    endforeach
  endif
endforeach

# Desktop file installation, with translations merged in
custom_target(
  input: 'data/com.markdeepwell.GitY.desktop',
  output: 'com.markdeepwell.GitY.desktop',
  command: [msgfmt, '--desktop', '--template=@INPUT@', '-d', po_dir, '-o', '@OUTPUT@'],
  depend_files: po_files,
  install: true,
  install_dir: get_option('datadir') / 'applications',
)

# AppStream metainfo installation, with translations merged in
custom_target(
  input: 'data/com.markdeepwell.GitY.metainfo.xml',
  output: 'com.markdeepwell.GitY.metainfo.xml',
  command: [msgfmt, '--xml', '--template=@INPUT@', '-d', po_dir, '-o', '@OUTPUT@'],
  depend_files: po_files,
  install: true,
  install_dir: get_option('datadir') / 'metainfo',
)

# Translations
subdir('po')

# Icon installation (SVG for scalable icons)

# 1. Install Normal (Scalable) App Icon
install_data(
  'data/icons/hicolor/scalable/apps/com.markdeepwell.GitY.svg',
  install_dir: get_option('datadir') / 'icons' / 'hicolor' / 'scalable' / 'apps',
)

# 2. Install Symbolic Icon
install_data(
  'data/icons/hicolor/symbolic/apps/com.markdeepwell.GitY-symbolic.svg',
  install_dir: get_option('datadir') / 'icons' / 'hicolor' / 'symbolic' / 'apps',
)

# Compile schemas in install location
install_schema_dir = get_option('prefix') / get_option('datadir') / 'glib-2.0' / 'schemas'
meson.add_install_script(
  'glib-compile-schemas',
  '@0@'.format(install_schema_dir),
)

# Set up environment for GSettings schema directory
# For development builds, use the build directory (where gschemas.compiled is)
# For installed builds, use the system directory
if get_option('buildtype') == 'debug'
  gsettings_schema_dir_env = 'GSETTINGS_SCHEMA_DIR=@0@'.format(meson.current_build_dir())
else
  installed_schema_dir = get_option('prefix') / get_option('datadir') / 'glib-2.0' / 'schemas'
  gsettings_schema_dir_env = 'GSETTINGS_SCHEMA_DIR=@0@'.format(installed_schema_dir)
endif

# Build Rust executable using Cargo
# The build.rs script handles resource and schema compilation
cargo_build_args = [
  'build',
  '--manifest-path', meson.current_source_dir() / 'Cargo.toml',
  '--target-dir', meson.current_build_dir() / 'target',
]

if build_profile == 'release'
  cargo_build_args += ['--release']
endif

cargo_build = custom_target(
  'cargo-build',
  build_by_default: true,
  build_always_stale: true,
  output: 'gity',
  command: [
    cargo,
    cargo_build_args,
  ],
  env: {
    'GSETTINGS_SCHEMA_DIR': '@0@'.format(meson.current_build_dir()),
    'MESON_PROJECT_VERSION': meson.project_version(),
    'GITY_LOCALEDIR': get_option('prefix') / get_option('localedir'),
  },
  console: true,
)

meson.add_install_script(
  'install',
  '-Dm755',
  meson.current_build_dir() / 'target' / build_profile / 'gity',
  get_option('prefix') / get_option('bindir') / 'gity',
)

gnome.post_install(
  glib_compile_schemas: true,
  gtk_update_icon_cache: true,
  update_desktop_database: true,
)
