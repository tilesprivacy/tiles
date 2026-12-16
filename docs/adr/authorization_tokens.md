# Authorization with UCAN


### Delegation token

- We create a delegation
- Then we wrap it in a delegation chain
- Then encode the chain to base64

- On getting the token
  - decode the container into DelegationChain, strp the base64
