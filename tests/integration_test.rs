// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]

use declarative_operating_system_configuration::{parse_manifest, ResourceKind};

#[test]
fn parse_manifest_reads_package_and_service_declarations() {
    // Arrange
    let manifest = "[package.curl]\ndesired = present\n\n[service.sshd]\ndesired = enabled\n";

    // Act
    let res = parse_manifest(manifest);

    // Assert
    let decls = res.expect("parse valid manifest");
    assert_eq!(decls.len(), 2);
    assert!(matches!(decls[0].kind, ResourceKind::Package));
}
