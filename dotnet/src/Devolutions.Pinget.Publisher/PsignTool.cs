using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using Devolutions.Pinget.Core;
using Devolutions.Psign.Core;

namespace Pinget.Publisher;

internal enum SignaturePolicy
{
    /// <summary>The signer must be currently valid and trusted.</summary>
    NewlySigned,

    /// <summary>The signer must be trusted, allowing expiry only with a trusted timestamp.</summary>
    Published,

    /// <summary>Verify digests, CMS signature, publisher and EKU without requiring current validity or chain trust.</summary>
    Superseded,
}

/// <summary>Verifies MSIX packages in-process with Devolutions.Psign.Core.</summary>
internal static class PsignTool
{
    private const string CodeSigningOid = "1.3.6.1.5.5.7.3.3";
    private const string TrustedCaHint = "Pass --trusted-ca with the signing root certificate when it is not trusted by default.";

    public static void Verify(
        string package,
        string publisher,
        IReadOnlyList<string> trustedCertificateAuthorities,
        SignaturePolicy policy)
    {
        try
        {
            var signature = MsixSignatureVerification.VerifyDigestsAndSignature(package);
            CheckSigningCertificate(signature.SignerCertificate, publisher, policy == SignaturePolicy.NewlySigned);
            if (policy != SignaturePolicy.Superseded)
                MsixSignatureVerification.VerifyTrust(package, signature, trustedCertificateAuthorities, policy == SignaturePolicy.Published);
        }
        catch (Exception ex) when (ex is PsignException or CryptographicException or IOException or UnauthorizedAccessException)
        {
            var hint = policy != SignaturePolicy.Superseded && trustedCertificateAuthorities.Count == 0 ? $"\n{TrustedCaHint}" : "";
            throw new PublisherException($"MSIX signature verification failed: {ex.Message}{hint}", ex);
        }
    }

    /// <summary>
    /// Verifies MSIX digests, CMS signature, publisher subject, Code Signing EKU, and current certificate validity
    /// without requiring chain trust anchors (used during <c>repository package</c>).
    /// </summary>
    public static void VerifyPackageSignature(string package, string publisher)
    {
        try
        {
            var signature = MsixSignatureVerification.VerifyDigestsAndSignature(package);
            CheckSigningCertificate(signature.SignerCertificate, publisher, requireCurrentValidity: true);
        }
        catch (PublisherException)
        {
            throw;
        }
        catch (Exception ex) when (ex is PsignException or CryptographicException or IOException or UnauthorizedAccessException)
        {
            throw new PublisherException($"MSIX signature verification failed: {ex.Message}", ex);
        }
    }

    public static void CheckSigningCertificate(byte[] der, string publisher, bool requireCurrentValidity = true)
    {
        X509Certificate2 certificate;
        try
        {
#if NET9_0_OR_GREATER
            certificate = X509CertificateLoader.LoadCertificate(der);
#else
            certificate = new X509Certificate2(der);
#endif
        }
        catch (CryptographicException ex)
        {
            throw new PublisherException("signing certificate could not be parsed", ex);
        }
        using (certificate)
        {
            var subject = certificate.Subject;
            if (!string.Equals(subject, publisher, StringComparison.OrdinalIgnoreCase))
                throw new PublisherException(
                    $"signing certificate subject does not match --publisher (expected \"{publisher}\", found \"{subject}\")");
            var now = DateTime.UtcNow;
            if (requireCurrentValidity
                && (now < certificate.NotBefore.ToUniversalTime() || now > certificate.NotAfter.ToUniversalTime()))
                throw new PublisherException("signing certificate is not currently valid");
            var codeSigning = certificate.Extensions.OfType<X509EnhancedKeyUsageExtension>()
                .Any(extension => extension.EnhancedKeyUsages.Cast<Oid>().Any(oid => oid.Value == CodeSigningOid));
            if (!codeSigning)
                throw new PublisherException("signing certificate must include the Code Signing enhanced key usage");
        }
    }
}
