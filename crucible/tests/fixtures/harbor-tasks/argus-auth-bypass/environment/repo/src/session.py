def read_session(token, decoder):
    claims = decoder(token, verify_exp=True)
    return claims
